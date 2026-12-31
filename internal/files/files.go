// Package files implements file filtering, recursive discovery, and content
// fingerprints shared by the watcher and reconciler.
package files

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"strings"
	"time"

	"screenshot-uploader/internal/config"
)

var skippedDirNames = map[string]struct{}{
	".git":         {},
	".hg":          {},
	".svn":         {},
	"node_modules": {},
}

// Relative returns a slash-separated path inside root.
func Relative(root, candidate string) (string, error) {
	rel, err := filepath.Rel(root, candidate)
	if err != nil {
		return "", err
	}
	if rel == "." || rel == "" {
		return "", errors.New("path is the configured root")
	}
	if rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return "", errors.New("path escapes the configured root")
	}
	return filepath.ToSlash(rel), nil
}

// Matches applies extension and exclusion rules. Directory checks are used to
// prune traversal but do not apply extension filtering.
func Matches(cfg config.Config, rel string, isDir bool) bool {
	rel = path.Clean(strings.TrimPrefix(filepath.ToSlash(rel), "/"))
	if rel == "." || rel == "" {
		return !isDir
	}
	for _, segment := range strings.Split(rel, "/") {
		if strings.HasPrefix(segment, ".") {
			return false
		}
	}
	base := path.Base(rel)
	if isDir {
		if _, skip := skippedDirNames[base]; skip {
			return false
		}
		for _, pattern := range cfg.ExcludePatterns {
			if matched, _ := path.Match(pattern, rel); matched {
				return false
			}
		}
		return true
	}
	ext := strings.ToLower(path.Ext(rel))
	included := false
	for _, allowed := range cfg.IncludeExtensions {
		if ext == strings.ToLower(allowed) {
			included = true
			break
		}
	}
	if !included {
		return false
	}
	for _, pattern := range cfg.ExcludePatterns {
		if matched, _ := path.Match(pattern, rel); matched {
			return false
		}
		if matched, _ := path.Match(pattern, base); matched {
			return false
		}
	}
	return true
}

// Walk recursively visits files accepted by cfg. Symlinks are never followed.
func Walk(
	ctx context.Context,
	root string,
	cfg config.Config,
	onFile func(localPath, relativePath string) error,
	onError func(error),
) error {
	if onFile == nil {
		return errors.New("onFile callback is required")
	}
	if onError == nil {
		onError = func(error) {}
	}
	root, err := filepath.Abs(root)
	if err != nil {
		return err
	}
	root, err = filepath.EvalSymlinks(root)
	if err != nil {
		return fmt.Errorf("resolve scan root: %w", err)
	}
	return filepath.WalkDir(root, func(localPath string, entry os.DirEntry, walkErr error) error {
		if walkErr != nil {
			onError(fmt.Errorf("walk %s: %w", localPath, walkErr))
			if entry != nil && entry.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		default:
		}
		if localPath == root {
			return nil
		}
		if entry.Type()&os.ModeSymlink != 0 {
			if entry.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := Relative(root, localPath)
		if err != nil {
			return nil
		}
		if entry.IsDir() {
			if !Matches(cfg, rel, true) {
				return filepath.SkipDir
			}
			return nil
		}
		if !entry.Type().IsRegular() || !Matches(cfg, rel, false) {
			return nil
		}
		if err := onFile(localPath, rel); err != nil {
			onError(fmt.Errorf("process %s: %w", localPath, err))
		}
		return nil
	})
}

// Fingerprint returns a SHA-256 digest of the file's current content.
func Fingerprint(localPath string) (string, error) {
	f, err := os.Open(localPath)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// FingerprintIfStable hashes a file only when its size and modification time are
// unchanged by the read and it has had time to settle. Reconciliation scans use
// this to avoid racing an active writer; the watcher will handle recent files.
func FingerprintIfStable(localPath string, minAge time.Duration) (string, bool, error) {
	before, err := os.Stat(localPath)
	if err != nil {
		return "", false, err
	}
	if !before.Mode().IsRegular() {
		return "", false, nil
	}
	if minAge > 0 && time.Since(before.ModTime()) < minAge {
		return "", false, nil
	}
	fingerprint, err := Fingerprint(localPath)
	if err != nil {
		return "", false, err
	}
	after, err := os.Stat(localPath)
	if err != nil {
		return "", false, err
	}
	if after.Size() != before.Size() || !after.ModTime().Equal(before.ModTime()) {
		return "", false, nil
	}
	return fingerprint, true, nil
}
