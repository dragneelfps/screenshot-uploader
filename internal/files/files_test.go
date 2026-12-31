package files

import (
	"context"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"screenshot-uploader/internal/config"
)

func testConfig() config.Config {
	return config.Config{
		IncludeExtensions: []string{".png", ".jpg"},
		ExcludePatterns:   []string{"private/*", "*.draft.png"},
	}
}

func TestMatches(t *testing.T) {
	cfg := testConfig()
	cases := []struct {
		rel  string
		dir  bool
		want bool
	}{
		{"screenshot.png", false, true},
		{"nested/photo.JPG", false, true},
		{"notes.txt", false, false},
		{"private/photo.png", false, false},
		{"one.draft.png", false, false},
		{"nested/one.draft.png", false, false},
		{".hidden/photo.png", false, false},
		{"nested", true, true},
		{"node_modules", true, false},
	}
	for _, tc := range cases {
		if got := Matches(cfg, tc.rel, tc.dir); got != tc.want {
			t.Errorf("Matches(%q, dir=%v) = %v, want %v", tc.rel, tc.dir, got, tc.want)
		}
	}
}

func TestWalkFindsNestedImagesAndSkipsOthers(t *testing.T) {
	root := t.TempDir()
	write := func(rel string) {
		full := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte("x"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write("one.png")
	write("nested/two.jpg")
	write("nested/deeper/three.png")
	write("notes.txt")
	write("private/secret.png")

	var found []string
	err := Walk(context.Background(), root, testConfig(), func(localPath, relativePath string) error {
		found = append(found, relativePath)
		return nil
	}, func(err error) {
		t.Errorf("walk error: %v", err)
	})
	if err != nil {
		t.Fatal(err)
	}
	slices.Sort(found)
	want := []string{"nested/deeper/three.png", "nested/two.jpg", "one.png"}
	if !slices.Equal(found, want) {
		t.Fatalf("found = %#v, want %#v", found, want)
	}
}

func TestFingerprintIfStableSkipsRecentAndUnstableFiles(t *testing.T) {
	path := filepath.Join(t.TempDir(), "image.png")
	if err := os.WriteFile(path, []byte("content"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, stable, err := FingerprintIfStable(path, time.Hour); err != nil {
		t.Fatal(err)
	} else if stable {
		t.Fatal("recent file should not be considered stable")
	}

	old := time.Now().Add(-2 * time.Hour)
	if err := os.Chtimes(path, old, old); err != nil {
		t.Fatal(err)
	}
	fingerprint, stable, err := FingerprintIfStable(path, time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	if !stable || len(fingerprint) != 64 {
		t.Fatalf("stable fingerprint = %q, %v", fingerprint, stable)
	}
}

func TestFingerprintChangesWithContent(t *testing.T) {
	path := filepath.Join(t.TempDir(), "image.png")
	if err := os.WriteFile(path, []byte("first"), 0o600); err != nil {
		t.Fatal(err)
	}
	first, err := Fingerprint(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte("second"), 0o600); err != nil {
		t.Fatal(err)
	}
	second, err := Fingerprint(path)
	if err != nil {
		t.Fatal(err)
	}
	if first == second || len(first) != 64 {
		t.Fatalf("unexpected fingerprints: %q, %q", first, second)
	}
}
