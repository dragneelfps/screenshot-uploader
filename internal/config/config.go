// Package config manages the versioned, user-editable application configuration.
package config

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"
)

const (
	SchemaVersion       = 1
	ProviderGoogleDrive = "google-drive"
	DefaultRemoteRoot   = "Screenshot Uploader"
)

// DefaultExtensions is deliberately conservative. Files are uploaded byte-for-byte
// and are never converted.
var DefaultExtensions = []string{
	".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tif", ".tiff", ".heic",
}

type Settings struct {
	Version   int         `json:"version"`
	Google    GoogleOAuth `json:"google"`
	Configs   []Config    `json:"configurations"`
	UpdatedAt time.Time   `json:"updatedAt"`
}

// GoogleOAuth is retained for backward compatibility with older installations
// where each user entered OAuth client credentials. New builds embed one
// application-owned OAuth client; these fields act as a legacy fallback only.
type GoogleOAuth struct {
	ClientID     string `json:"clientId"`
	ClientSecret string `json:"clientSecret"`
}

type Config struct {
	ID                string    `json:"id"`
	Name              string    `json:"name"`
	LocalRoot         string    `json:"localRoot"`
	Provider          string    `json:"provider"`
	RemoteRoot        string    `json:"remoteRoot"`
	Enabled           bool      `json:"enabled"`
	IncludeExtensions []string  `json:"includeExtensions"`
	ExcludePatterns   []string  `json:"excludePatterns"`
	CreatedAt         time.Time `json:"createdAt"`
	UpdatedAt         time.Time `json:"updatedAt"`
}

// Store serializes access to a Settings document and replaces it atomically.
type Store struct {
	mu       sync.RWMutex
	path     string
	settings Settings
}

func NewStore(path string) (*Store, error) {
	s := &Store{path: path}
	data, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		s.settings = Settings{
			Version:   SchemaVersion,
			Configs:   []Config{},
			UpdatedAt: time.Now().UTC(),
		}
		if err := s.saveLocked(); err != nil {
			return nil, err
		}
		return s, nil
	}
	if err != nil {
		return nil, fmt.Errorf("read configuration: %w", err)
	}
	if err := json.Unmarshal(data, &s.settings); err != nil {
		return nil, fmt.Errorf("decode %s: %w", path, err)
	}
	if s.settings.Version == 0 {
		s.settings.Version = SchemaVersion
	}
	if s.settings.Version > SchemaVersion {
		return nil, fmt.Errorf("configuration version %d is newer than this application supports (%d)", s.settings.Version, SchemaVersion)
	}
	if s.settings.Configs == nil {
		s.settings.Configs = []Config{}
	}
	for i := range s.settings.Configs {
		normalize(&s.settings.Configs[i])
	}
	return s, nil
}

func (s *Store) Path() string { return s.path }

func (s *Store) Snapshot() Settings {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return cloneSettings(s.settings)
}

func (s *Store) GoogleOAuth() GoogleOAuth {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.settings.Google
}

func (s *Store) Configs() []Config {
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]Config, len(s.settings.Configs))
	for i := range s.settings.Configs {
		out[i] = cloneConfig(s.settings.Configs[i])
	}
	return out
}

func (s *Store) Config(id string) (Config, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	for _, c := range s.settings.Configs {
		if c.ID == id {
			return cloneConfig(c), true
		}
	}
	return Config{}, false
}

func (s *Store) Add(c Config) (Config, error) {
	c.ID = newID()
	c.CreatedAt = time.Now().UTC()
	c.UpdatedAt = c.CreatedAt
	normalize(&c)
	if err := Validate(c, true); err != nil {
		return Config{}, err
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	s.settings.Configs = append(s.settings.Configs, c)
	if err := s.persistLocked(); err != nil {
		s.settings.Configs = s.settings.Configs[:len(s.settings.Configs)-1]
		return Config{}, err
	}
	return cloneConfig(c), nil
}

func (s *Store) Update(c Config) error {
	normalize(&c)
	if c.ID == "" {
		return errors.New("configuration ID is required")
	}
	if err := Validate(c, true); err != nil {
		return err
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.settings.Configs {
		if s.settings.Configs[i].ID == c.ID {
			old := s.settings.Configs[i]
			c.CreatedAt = old.CreatedAt
			c.UpdatedAt = time.Now().UTC()
			s.settings.Configs[i] = cloneConfig(c)
			if err := s.persistLocked(); err != nil {
				s.settings.Configs[i] = old
				return err
			}
			return nil
		}
	}
	return errors.New("configuration not found")
}

func (s *Store) SetEnabled(id string, enabled bool) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.settings.Configs {
		if s.settings.Configs[i].ID == id {
			old := s.settings.Configs[i]
			s.settings.Configs[i].Enabled = enabled
			s.settings.Configs[i].UpdatedAt = time.Now().UTC()
			if err := s.persistLocked(); err != nil {
				s.settings.Configs[i] = old
				return err
			}
			return nil
		}
	}
	return errors.New("configuration not found")
}

func (s *Store) Delete(id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.settings.Configs {
		if s.settings.Configs[i].ID == id {
			old := s.settings.Configs
			s.settings.Configs = append(append([]Config(nil), s.settings.Configs[:i]...), s.settings.Configs[i+1:]...)
			if err := s.persistLocked(); err != nil {
				s.settings.Configs = old
				return err
			}
			return nil
		}
	}
	return errors.New("configuration not found")
}

func (s *Store) SetGoogleOAuth(oauth GoogleOAuth) error {
	oauth.ClientID = strings.TrimSpace(oauth.ClientID)
	oauth.ClientSecret = strings.TrimSpace(oauth.ClientSecret)
	s.mu.Lock()
	defer s.mu.Unlock()
	old := s.settings.Google
	s.settings.Google = oauth
	if err := s.persistLocked(); err != nil {
		s.settings.Google = old
		return err
	}
	return nil
}

func (s *Store) persistLocked() error {
	s.settings.Version = SchemaVersion
	s.settings.UpdatedAt = time.Now().UTC()
	return s.saveLocked()
}

func (s *Store) saveLocked() error {
	if err := os.MkdirAll(filepath.Dir(s.path), 0o700); err != nil {
		return fmt.Errorf("create configuration directory: %w", err)
	}
	data, err := json.MarshalIndent(s.settings, "", "  ")
	if err != nil {
		return fmt.Errorf("encode configuration: %w", err)
	}
	tmp := s.path + ".tmp"
	if err := os.WriteFile(tmp, append(data, '\n'), 0o600); err != nil {
		return fmt.Errorf("write configuration: %w", err)
	}
	if err := os.Rename(tmp, s.path); err != nil {
		_ = os.Remove(tmp)
		return fmt.Errorf("replace configuration: %w", err)
	}
	return nil
}

func Validate(c Config, checkLocalRoot bool) error {
	if strings.TrimSpace(c.Name) == "" {
		return errors.New("name is required")
	}
	if c.Provider != ProviderGoogleDrive {
		return fmt.Errorf("unsupported provider %q", c.Provider)
	}
	if strings.TrimSpace(c.LocalRoot) == "" {
		return errors.New("local folder is required")
	}
	if !filepath.IsAbs(c.LocalRoot) {
		return errors.New("local folder must be an absolute path")
	}
	if checkLocalRoot {
		info, err := os.Stat(c.LocalRoot)
		if err != nil {
			return fmt.Errorf("local folder is not accessible: %w", err)
		}
		if !info.IsDir() {
			return errors.New("local folder is not a directory")
		}
	}
	if len(c.IncludeExtensions) == 0 {
		return errors.New("at least one file extension is required")
	}
	for _, pattern := range c.ExcludePatterns {
		if _, err := path.Match(pattern, "test"); err != nil {
			return fmt.Errorf("invalid exclusion pattern %q: %w", pattern, err)
		}
	}
	if _, err := RemoteRootSegments(c.RemoteRoot); err != nil {
		return err
	}
	return nil
}

// RemoteRootSegments validates and splits a slash-separated remote folder path.
func RemoteRootSegments(remoteRoot string) ([]string, error) {
	raw := strings.ReplaceAll(strings.TrimSpace(remoteRoot), "\\", "/")
	for _, part := range strings.Split(raw, "/") {
		if part == ".." {
			return nil, errors.New("remote folder must not contain parent segments")
		}
	}
	clean := path.Clean("/" + raw)
	clean = strings.TrimPrefix(clean, "/")
	if clean == "" || clean == "." {
		return nil, errors.New("remote folder is required")
	}
	parts := strings.Split(clean, "/")
	for _, part := range parts {
		if part == "" || part == "." || part == ".." {
			return nil, errors.New("remote folder must not contain empty or parent segments")
		}
	}
	return parts, nil
}

// NormalizeRemoteRoot returns a clean remote path suitable for storage.
func NormalizeRemoteRoot(remoteRoot string) string {
	parts, err := RemoteRootSegments(remoteRoot)
	if err != nil {
		return strings.TrimSpace(remoteRoot)
	}
	return strings.Join(parts, "/")
}

func normalize(c *Config) {
	c.Name = strings.TrimSpace(c.Name)
	c.LocalRoot = filepath.Clean(strings.TrimSpace(c.LocalRoot))
	if abs, err := filepath.Abs(c.LocalRoot); err == nil {
		c.LocalRoot = abs
	}
	if c.Provider == "" {
		c.Provider = ProviderGoogleDrive
	}
	c.RemoteRoot = NormalizeRemoteRoot(c.RemoteRoot)
	c.IncludeExtensions = NormalizeExtensions(c.IncludeExtensions)
	c.ExcludePatterns = normalizePatterns(c.ExcludePatterns)
}

func NormalizeExtensions(extensions []string) []string {
	var out []string
	for _, ext := range extensions {
		ext = strings.ToLower(strings.TrimSpace(ext))
		if ext == "" {
			continue
		}
		if !strings.HasPrefix(ext, ".") {
			ext = "." + ext
		}
		if !slices.Contains(out, ext) {
			out = append(out, ext)
		}
	}
	if len(out) == 0 {
		out = append(out, DefaultExtensions...)
	}
	return out
}

func normalizePatterns(patterns []string) []string {
	var out []string
	for _, pattern := range patterns {
		for _, piece := range strings.Split(pattern, "\n") {
			piece = strings.TrimSpace(strings.ReplaceAll(piece, "\\", "/"))
			if piece != "" && !slices.Contains(out, piece) {
				out = append(out, piece)
			}
		}
	}
	return out
}

func newID() string {
	var b [8]byte
	if _, err := rand.Read(b[:]); err != nil {
		return fmt.Sprintf("%d", time.Now().UnixNano())
	}
	return hex.EncodeToString(b[:])
}

func cloneSettings(in Settings) Settings {
	out := in
	out.Configs = make([]Config, len(in.Configs))
	for i := range in.Configs {
		out.Configs[i] = cloneConfig(in.Configs[i])
	}
	return out
}

func cloneConfig(in Config) Config {
	out := in
	out.IncludeExtensions = append([]string(nil), in.IncludeExtensions...)
	out.ExcludePatterns = append([]string(nil), in.ExcludePatterns...)
	return out
}
