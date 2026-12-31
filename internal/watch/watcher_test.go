package watch

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"

	"screenshot-uploader/internal/config"
)

func TestWatcherFindsNestedDirectoriesCreatedAtRuntime(t *testing.T) {
	root := t.TempDir()
	cfg := config.Config{
		LocalRoot:         root,
		IncludeExtensions: []string{".png"},
	}
	found := make(chan DiscoveredFile, 4)
	errs := make(chan error, 4)
	watcher, err := New(cfg, func(file DiscoveredFile) { found <- file }, func(err error) { errs <- err })
	if err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- watcher.Run(ctx) }()
	time.Sleep(300 * time.Millisecond)

	nested := filepath.Join(root, "one", "two", "three")
	if err := os.MkdirAll(nested, 0o755); err != nil {
		t.Fatal(err)
	}
	image := filepath.Join(nested, "screenshot.png")
	if err := os.WriteFile(image, []byte("image bytes"), 0o600); err != nil {
		t.Fatal(err)
	}

	select {
	case file := <-found:
		expectedRel := filepath.ToSlash(filepath.Join("one", "two", "three", "screenshot.png"))
		if file.RelativePath != expectedRel {
			t.Fatalf("relative path = %q, want %q", file.RelativePath, expectedRel)
		}
		if file.Fingerprint == "" {
			t.Fatal("empty fingerprint")
		}
	case err := <-errs:
		t.Fatalf("watcher error: %v", err)
	case <-time.After(8 * time.Second):
		t.Fatal("timed out waiting for nested file")
	}

	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("watcher stopped with error: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("watcher did not stop")
	}
}

func TestWatcherIgnoresUnsupportedExtensions(t *testing.T) {
	root := t.TempDir()
	cfg := config.Config{
		LocalRoot:         root,
		IncludeExtensions: []string{".png"},
	}
	found := make(chan DiscoveredFile, 1)
	watcher, err := New(cfg, func(file DiscoveredFile) { found <- file }, func(error) {})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go watcher.Run(ctx)
	time.Sleep(300 * time.Millisecond)

	if err := os.WriteFile(filepath.Join(root, "notes.txt"), []byte("not an image"), 0o600); err != nil {
		t.Fatal(err)
	}
	select {
	case file := <-found:
		t.Fatalf("unexpected file: %#v", file)
	case <-time.After(2 * time.Second):
	}
}
