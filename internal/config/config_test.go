package config

import (
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"testing"
)

func TestStorePersistsAndNormalizesConfigurations(t *testing.T) {
	root := t.TempDir()
	storePath := filepath.Join(t.TempDir(), "config", "config.json")
	store, err := NewStore(storePath)
	if err != nil {
		t.Fatal(err)
	}

	added, err := store.Add(Config{
		Name:              " Screenshots ",
		LocalRoot:         root,
		Provider:          ProviderGoogleDrive,
		RemoteRoot:        "/My Screenshots/Work/",
		Enabled:           true,
		IncludeExtensions: []string{"PNG", ".jpg", "png"},
		ExcludePatterns:   []string{" temp/* ", "temp/*"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if added.Name != "Screenshots" {
		t.Fatalf("name = %q", added.Name)
	}
	if added.RemoteRoot != "My Screenshots/Work" {
		t.Fatalf("remote root = %q", added.RemoteRoot)
	}
	if !slices.Equal(added.IncludeExtensions, []string{".png", ".jpg"}) {
		t.Fatalf("extensions = %#v", added.IncludeExtensions)
	}
	if !slices.Equal(added.ExcludePatterns, []string{"temp/*"}) {
		t.Fatalf("exclude patterns = %#v", added.ExcludePatterns)
	}

	reloaded, err := NewStore(storePath)
	if err != nil {
		t.Fatal(err)
	}
	if got := reloaded.Configs(); len(got) != 1 || got[0].ID != added.ID {
		t.Fatalf("reloaded configs = %#v", got)
	}

	added.Enabled = false
	added.Name = "Renamed"
	if err := reloaded.Update(added); err != nil {
		t.Fatal(err)
	}
	reloaded.SetGoogleOAuth(GoogleOAuth{ClientID: "id", ClientSecret: "secret"})
	final, err := NewStore(storePath)
	if err != nil {
		t.Fatal(err)
	}
	cfg, ok := final.Config(added.ID)
	if !ok || cfg.Enabled || cfg.Name != "Renamed" {
		t.Fatalf("updated config = %#v, found=%v", cfg, ok)
	}
	if final.GoogleOAuth().ClientID != "id" {
		t.Fatalf("google settings were not persisted")
	}
	info, err := os.Stat(storePath)
	if err != nil {
		t.Fatal(err)
	}
	if runtime.GOOS != "windows" && info.Mode().Perm()&0o077 != 0 {
		t.Fatalf("configuration permissions are too broad: %v", info.Mode().Perm())
	}
}

func TestValidateRejectsInvalidInput(t *testing.T) {
	root := t.TempDir()
	valid := Config{
		Name:              "Screenshots",
		LocalRoot:         root,
		Provider:          ProviderGoogleDrive,
		RemoteRoot:        "Screenshots",
		IncludeExtensions: []string{".png"},
	}
	if err := Validate(valid, true); err != nil {
		t.Fatalf("valid config rejected: %v", err)
	}

	cases := []struct {
		name   string
		mutate func(*Config)
	}{
		{"missing name", func(c *Config) { c.Name = "" }},
		{"relative root", func(c *Config) { c.LocalRoot = "." }},
		{"missing root", func(c *Config) { c.LocalRoot = filepath.Join(root, "missing") }},
		{"unsupported provider", func(c *Config) { c.Provider = "ftp" }},
		{"parent remote segment", func(c *Config) { c.RemoteRoot = "../escape" }},
		{"invalid glob", func(c *Config) { c.ExcludePatterns = []string{"["} }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cfg := valid
			tc.mutate(&cfg)
			if err := Validate(cfg, true); err == nil {
				t.Fatal("expected validation error")
			}
		})
	}
}

func TestRemoteRootSegments(t *testing.T) {
	parts, err := RemoteRootSegments(`\Screenshots\Work\`)
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(parts, []string{"Screenshots", "Work"}) {
		t.Fatalf("parts = %#v", parts)
	}
	if _, err := RemoteRootSegments(".."); err == nil {
		t.Fatal("expected parent path to be rejected")
	}
}
