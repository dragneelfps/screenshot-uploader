// Package credentials stores OAuth tokens in the operating system keychain and
// falls back to an owner-only file when no keychain service is available.
package credentials

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/zalando/go-keyring"
)

const keyringService = "screenshot-uploader"

type Store struct {
	tokenDir string
}

func NewStore(tokenDir string) (*Store, error) {
	if err := os.MkdirAll(tokenDir, 0o700); err != nil {
		return nil, fmt.Errorf("create token directory: %w", err)
	}
	return &Store{tokenDir: tokenDir}, nil
}

// Save stores a token. The returned bool reports that the file fallback was
// used, which is useful for a non-sensitive UI warning.
func (s *Store) Save(accountKey string, tokenJSON []byte) (bool, error) {
	if err := keyring.Set(keyringService, accountKey, string(tokenJSON)); err == nil {
		_ = os.Remove(s.tokenPath(accountKey))
		return false, nil
	}
	if err := os.WriteFile(s.tokenPath(accountKey), tokenJSON, 0o600); err != nil {
		return true, fmt.Errorf("store credentials: %w", err)
	}
	return true, nil
}

func (s *Store) Load(accountKey string) ([]byte, error) {
	value, err := keyring.Get(keyringService, accountKey)
	if err == nil && value != "" {
		return []byte(value), nil
	}
	// Keyring can be unavailable on minimal Linux desktops. Fall through to
	// the protected fallback file.
	data, fileErr := os.ReadFile(s.tokenPath(accountKey))
	if fileErr != nil {
		if errors.Is(fileErr, os.ErrNotExist) {
			return nil, os.ErrNotExist
		}
		return nil, fmt.Errorf("read fallback credentials: %w", fileErr)
	}
	return data, nil
}

func (s *Store) Exists(accountKey string) bool {
	_, err := s.Load(accountKey)
	return err == nil
}

func (s *Store) Delete(accountKey string) error {
	keyringErr := keyring.Delete(keyringService, accountKey)
	if errors.Is(keyringErr, keyring.ErrNotFound) {
		keyringErr = nil
	}
	fileErr := os.Remove(s.tokenPath(accountKey))
	if errors.Is(fileErr, os.ErrNotExist) {
		fileErr = nil
	}
	if keyringErr != nil || fileErr != nil {
		return fmt.Errorf("remove credentials: %w", errors.Join(keyringErr, fileErr))
	}
	return nil
}

func (s *Store) tokenPath(accountKey string) string {
	safe := strings.Map(func(r rune) rune {
		switch {
		case r >= 'a' && r <= 'z', r >= 'A' && r <= 'Z', r >= '0' && r <= '9', r == '-', r == '_':
			return r
		default:
			return '_'
		}
	}, accountKey)
	return filepath.Join(s.tokenDir, safe+".json")
}
