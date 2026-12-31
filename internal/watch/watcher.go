// Package watch implements recursive filesystem watching with per-file
// debouncing and stability checks.
package watch

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/fsnotify/fsnotify"

	"screenshot-uploader/internal/config"
	"screenshot-uploader/internal/files"
)

const (
	debounceDuration  = 600 * time.Millisecond
	stabilityInterval = 800 * time.Millisecond
)

type DiscoveredFile struct {
	LocalPath    string
	RelativePath string
	Fingerprint  string
}

type Watcher struct {
	cfg     config.Config
	onFile  func(DiscoveredFile)
	onError func(error)
	fs      *fsnotify.Watcher
	runCtx  context.Context

	mu      sync.Mutex
	watched map[string]struct{}
	pending map[string]*pendingFile
}

type pendingFile struct {
	generation uint64
	timer      *time.Timer
}

func New(cfg config.Config, onFile func(DiscoveredFile), onError func(error)) (*Watcher, error) {
	fs, err := fsnotify.NewWatcher()
	if err != nil {
		return nil, fmt.Errorf("create filesystem watcher: %w", err)
	}
	if onFile == nil {
		fs.Close()
		return nil, errors.New("onFile callback is required")
	}
	if onError == nil {
		onError = func(error) {}
	}
	return &Watcher{
		cfg:     cfg,
		onFile:  onFile,
		onError: onError,
		fs:      fs,
		watched: make(map[string]struct{}),
		pending: make(map[string]*pendingFile),
	}, nil
}

// Run watches until ctx is canceled or the watcher fails.
func (w *Watcher) Run(ctx context.Context) error {
	defer w.fs.Close()
	root, err := filepath.Abs(w.cfg.LocalRoot)
	if err != nil {
		return err
	}
	// Resolve a user-selected symlink itself, but never follow symlinks found
	// inside the tree.
	root, err = filepath.EvalSymlinks(root)
	if err != nil {
		return fmt.Errorf("resolve watch root %s: %w", root, err)
	}
	info, err := os.Stat(root)
	if err != nil {
		return fmt.Errorf("watch %s: %w", root, err)
	}
	if !info.IsDir() {
		return fmt.Errorf("watch %s: not a directory", root)
	}
	w.cfg.LocalRoot = root
	runCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	w.runCtx = runCtx
	defer w.stopPending()

	// Schedule existing files as well as scanning them from the engine. The
	// queue upsert is idempotent, and this closes the gap between installing
	// watches and completing the startup scan.
	if err := w.addTree(root, true); err != nil {
		return err
	}

	for {
		select {
		case <-ctx.Done():
			return nil
		case event, ok := <-w.fs.Events:
			if !ok {
				return errors.New("filesystem watcher stopped unexpectedly")
			}
			w.handleEvent(event)
		case watchErr, ok := <-w.fs.Errors:
			if !ok {
				return errors.New("filesystem watcher error channel closed")
			}
			w.onError(fmt.Errorf("filesystem watcher: %w", watchErr))
		}
	}
}

func (w *Watcher) handleEvent(event fsnotify.Event) {
	rel, err := files.Relative(w.cfg.LocalRoot, event.Name)
	if err != nil {
		return
	}
	info, statErr := os.Stat(event.Name)
	isDir := statErr == nil && info.IsDir()

	if event.Op&fsnotify.Create != 0 {
		if isDir {
			if files.Matches(w.cfg, rel, true) {
				if err := w.addTree(event.Name, true); err != nil {
					w.onError(err)
				}
			}
			return
		}
		if statErr == nil && files.Matches(w.cfg, rel, false) {
			w.schedule(event.Name)
		}
		return
	}

	if event.Op&fsnotify.Write != 0 {
		if statErr == nil && !isDir && files.Matches(w.cfg, rel, false) {
			w.schedule(event.Name)
		}
		return
	}

	if event.Op&fsnotify.Rename != 0 {
		w.unschedule(event.Name)
		w.forgetTree(event.Name)
		return
	}
	if event.Op&fsnotify.Remove != 0 {
		w.unschedule(event.Name)
		// fsnotify removes watches for deleted directories automatically. Forget
		// their paths so a recreated directory is watched again.
		w.forgetTree(event.Name)
	}
}

// addTree installs watches recursively. If scheduleExisting is true, files that
// already exist in a newly created directory are processed because their create
// events may have occurred before the watch was installed.
func (w *Watcher) addTree(root string, scheduleExisting bool) error {
	if w.runCtx != nil {
		select {
		case <-w.runCtx.Done():
			return w.runCtx.Err()
		default:
		}
	}
	root, err := filepath.Abs(root)
	if err != nil {
		return err
	}
	return filepath.WalkDir(root, func(current string, entry os.DirEntry, walkErr error) error {
		if walkErr != nil {
			w.onError(fmt.Errorf("watch tree %s: %w", current, walkErr))
			if entry != nil && entry.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		if entry.Type()&os.ModeSymlink != 0 {
			if entry.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := files.Relative(w.cfg.LocalRoot, current)
		if current != w.cfg.LocalRoot {
			if err != nil {
				return nil
			}
			if entry.IsDir() {
				if !files.Matches(w.cfg, rel, true) {
					return filepath.SkipDir
				}
			}
		}
		if entry.IsDir() {
			w.addWatch(current)
			return nil
		}
		if scheduleExisting && entry.Type().IsRegular() && files.Matches(w.cfg, rel, false) {
			w.schedule(current)
		}
		return nil
	})
}

func (w *Watcher) addWatch(dir string) {
	w.mu.Lock()
	if _, ok := w.watched[dir]; ok {
		w.mu.Unlock()
		return
	}
	w.mu.Unlock()
	if err := w.fs.Add(dir); err != nil {
		// A directory may disappear between discovery and Add. The periodic
		// reconciler is the safety net.
		if !os.IsNotExist(err) {
			w.onError(fmt.Errorf("watch directory %s: %w", dir, err))
		}
		return
	}
	w.mu.Lock()
	w.watched[dir] = struct{}{}
	w.mu.Unlock()
}

func (w *Watcher) schedule(localPath string) {
	w.mu.Lock()
	item, ok := w.pending[localPath]
	if !ok {
		item = &pendingFile{}
		w.pending[localPath] = item
	}
	item.generation++
	generation := item.generation
	if item.timer != nil {
		item.timer.Stop()
	}
	item.timer = time.AfterFunc(debounceDuration, func() {
		w.awaitStable(w.runCtx, localPath, generation)
	})
	w.mu.Unlock()
}

func (w *Watcher) awaitStable(ctx context.Context, localPath string, generation uint64) {
	if ctx == nil {
		return
	}
	var lastSize int64 = -1
	var lastMod time.Time
	for {
		if !w.isCurrent(ctx, localPath, generation) {
			return
		}
		info, err := os.Stat(localPath)
		if err != nil {
			if !errors.Is(err, os.ErrNotExist) {
				w.onError(fmt.Errorf("check upload candidate %s: %w", localPath, err))
			}
			w.clear(localPath, generation)
			return
		}
		if !info.Mode().IsRegular() {
			w.clear(localPath, generation)
			return
		}
		if lastSize == info.Size() && lastMod.Equal(info.ModTime()) {
			fingerprint, err := files.Fingerprint(localPath)
			if err != nil {
				w.onError(fmt.Errorf("fingerprint %s: %w", localPath, err))
				w.clear(localPath, generation)
				return
			}
			if !w.isCurrent(ctx, localPath, generation) {
				return
			}
			rel, err := files.Relative(w.cfg.LocalRoot, localPath)
			if err == nil && files.Matches(w.cfg, rel, false) {
				w.onFile(DiscoveredFile{
					LocalPath:    localPath,
					RelativePath: rel,
					Fingerprint:  fingerprint,
				})
			}
			w.clear(localPath, generation)
			return
		}
		lastSize = info.Size()
		lastMod = info.ModTime()

		timer := time.NewTimer(stabilityInterval)
		select {
		case <-ctx.Done():
			timer.Stop()
			return
		case <-timer.C:
		}
	}
}

func (w *Watcher) isCurrent(ctx context.Context, localPath string, generation uint64) bool {
	select {
	case <-ctx.Done():
		return false
	default:
	}
	w.mu.Lock()
	defer w.mu.Unlock()
	item, ok := w.pending[localPath]
	return ok && item.generation == generation
}

func (w *Watcher) clear(localPath string, generation uint64) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if item, ok := w.pending[localPath]; ok && item.generation == generation {
		if item.timer != nil {
			item.timer.Stop()
		}
		delete(w.pending, localPath)
	}
}

func (w *Watcher) unschedule(localPath string) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if item, ok := w.pending[localPath]; ok {
		if item.timer != nil {
			item.timer.Stop()
		}
		delete(w.pending, localPath)
	}
}

func (w *Watcher) forgetTree(root string) {
	prefix := root + string(filepath.Separator)
	w.mu.Lock()
	var stale []string
	for dir := range w.watched {
		if dir == root || strings.HasPrefix(dir, prefix) {
			stale = append(stale, dir)
			delete(w.watched, dir)
		}
	}
	w.mu.Unlock()
	for _, dir := range stale {
		_ = w.fs.Remove(dir)
	}
}

func (w *Watcher) stopPending() {
	w.mu.Lock()
	defer w.mu.Unlock()
	for path, item := range w.pending {
		if item.timer != nil {
			item.timer.Stop()
		}
		delete(w.pending, path)
	}
}
