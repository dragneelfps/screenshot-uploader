// Package apppaths resolves platform-appropriate per-user storage locations.
package apppaths

import (
	"fmt"
	"os"
	"path/filepath"
)

const AppDirName = "screenshot-uploader"

type Paths struct {
	ConfigDir  string
	DataDir    string
	LogDir     string
	TokenDir   string
	ConfigFile string
	Database   string
	LogFile    string
}

func Default() (Paths, error) {
	configBase, err := os.UserConfigDir()
	if err != nil {
		return Paths{}, fmt.Errorf("resolve user configuration directory: %w", err)
	}
	cacheBase, err := os.UserCacheDir()
	if err != nil {
		return Paths{}, fmt.Errorf("resolve user cache directory: %w", err)
	}

	configDir := filepath.Join(configBase, AppDirName)
	dataDir := filepath.Join(cacheBase, AppDirName)
	logDir := filepath.Join(dataDir, "logs")
	tokenDir := filepath.Join(configDir, "tokens")

	paths := Paths{
		ConfigDir:  configDir,
		DataDir:    dataDir,
		LogDir:     logDir,
		TokenDir:   tokenDir,
		ConfigFile: filepath.Join(configDir, "config.json"),
		Database:   filepath.Join(dataDir, "uploads.db"),
		LogFile:    filepath.Join(logDir, "app.log"),
	}
	for _, dir := range []string{paths.ConfigDir, paths.DataDir, paths.LogDir, paths.TokenDir} {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return Paths{}, fmt.Errorf("create %s: %w", dir, err)
		}
	}
	return paths, nil
}
