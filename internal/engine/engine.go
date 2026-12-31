// Package engine coordinates watchers, reconciliation scans, queue workers, and
// cloud providers.
package engine

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"log/slog"
	"math/rand/v2"
	"os"
	"sync"
	"time"

	"screenshot-uploader/internal/config"
	"screenshot-uploader/internal/credentials"
	"screenshot-uploader/internal/files"
	"screenshot-uploader/internal/oauthconfig"
	"screenshot-uploader/internal/provider"
	"screenshot-uploader/internal/provider/drive"
	"screenshot-uploader/internal/store"
	"screenshot-uploader/internal/watch"
)

const (
	workerCount      = 3
	scanInterval     = 5 * time.Minute
	workerPollPeriod = time.Second
)

type ConfigStatus struct {
	Enabled       bool
	AuthReady     bool
	WatcherActive bool
	RuntimeError  string
	Queue         store.Stats
}

type Status struct {
	Running bool
	Configs map[string]ConfigStatus
}

type Engine struct {
	configs     *config.Store
	uploads     *store.Store
	credentials *credentials.Store
	logger      *slog.Logger

	lifecycleMu sync.Mutex
	mu          sync.Mutex
	cancel      context.CancelFunc
	wg          sync.WaitGroup
	running     bool
	status      map[string]*ConfigStatus
}

func New(configs *config.Store, uploads *store.Store, credentials *credentials.Store, logger *slog.Logger) *Engine {
	return &Engine{
		configs:     configs,
		uploads:     uploads,
		credentials: credentials,
		logger:      logger,
		status:      make(map[string]*ConfigStatus),
	}
}

// Start starts all enabled configurations.
func (e *Engine) Start() error {
	return e.Reload()
}

// Reload safely stops the current generation and starts a new one. Queued work
// survives because it is persisted before this method is called.
func (e *Engine) Reload() error {
	e.lifecycleMu.Lock()
	defer e.lifecycleMu.Unlock()
	e.stop()
	return e.start()
}

func (e *Engine) start() error {
	ctx, cancel := context.WithCancel(context.Background())
	configs := e.configs.Configs()
	oauthSettings := e.configs.GoogleOAuth()
	oauthClient, oauthErr := oauthconfig.Resolve(oauthSettings.ClientID, oauthSettings.ClientSecret)
	if oauthErr != nil {
		e.logger.Warn("Google OAuth client is not configured", "error", oauthErr)
	} else {
		e.logger.Info("Google OAuth client configured", "source", oauthClient.Source)
	}

	e.mu.Lock()
	e.cancel = cancel
	e.running = true
	e.status = make(map[string]*ConfigStatus, len(configs))
	for _, cfg := range configs {
		e.status[cfg.ID] = &ConfigStatus{Enabled: cfg.Enabled}
	}
	e.mu.Unlock()

	if err := e.uploads.RecoverInterrupted(ctx); err != nil {
		e.logger.Error("recover upload queue", "error", err)
		e.setRuntimeError("", "The upload queue could not be recovered: "+err.Error())
	}

	providers := make(map[string]provider.Provider)
	var activeIDs []string
	for _, cfg := range configs {
		st := &ConfigStatus{Enabled: cfg.Enabled, WatcherActive: false}
		e.mu.Lock()
		e.status[cfg.ID] = st
		e.mu.Unlock()
		if !cfg.Enabled {
			continue
		}
		if oauthErr != nil {
			e.setRuntimeError(cfg.ID, oauthErr.Error())
			continue
		}
		prov, authErr := e.buildProvider(ctx, cfg, oauthClient)
		if authErr != nil {
			e.setRuntimeError(cfg.ID, authErr.Error())
			if cfg.Enabled {
				e.watcherActive(cfg.ID, false)
			}
		} else {
			providers[cfg.ID] = prov
			activeIDs = append(activeIDs, cfg.ID)
			e.mu.Lock()
			if current := e.status[cfg.ID]; current != nil {
				current.AuthReady = true
			}
			e.mu.Unlock()
		}
	}

	wake := make(chan struct{}, 1)
	enqueue := func(cfg config.Config) func(watch.DiscoveredFile) {
		return func(file watch.DiscoveredFile) {
			if err := e.uploads.Enqueue(ctx, cfg.ID, file.LocalPath, file.RelativePath, file.Fingerprint); err != nil {
				e.logger.Error("queue discovered file", "config", cfg.ID, "path", file.LocalPath, "error", err)
				e.setRuntimeError(cfg.ID, "Could not queue a discovered file: "+err.Error())
				return
			}
			e.notify(wake)
		}
	}
	report := func(cfg config.Config) func(error) {
		return func(err error) {
			if ctx.Err() != nil {
				return
			}
			e.logger.Warn("filesystem watcher", "config", cfg.ID, "error", err)
			e.setRuntimeError(cfg.ID, err.Error())
		}
	}

	for _, cfg := range configs {
		if !cfg.Enabled {
			continue
		}
		cfg := cfg
		watcher, err := watch.New(cfg, enqueue(cfg), report(cfg))
		if err != nil {
			e.setRuntimeError(cfg.ID, err.Error())
			continue
		}
		e.watcherActive(cfg.ID, true)
		e.wg.Add(1)
		go func() {
			defer e.wg.Done()
			err := watcher.Run(ctx)
			e.watcherActive(cfg.ID, false)
			if err != nil && ctx.Err() == nil {
				e.logger.Warn("watcher stopped", "config", cfg.ID, "error", err)
				e.setRuntimeError(cfg.ID, "Filesystem watcher stopped: "+err.Error())
			}
		}()

		e.wg.Add(1)
		go func() {
			defer e.wg.Done()
			e.scanLoop(ctx, cfg, wake)
		}()
	}

	for range workerCount {
		e.wg.Add(1)
		go func() {
			defer e.wg.Done()
			e.worker(ctx, activeIDs, providers, wake)
		}()
	}

	e.logger.Info("engine started", "configurations", len(configs), "authenticated", len(activeIDs))
	return nil
}

func (e *Engine) Stop() {
	e.lifecycleMu.Lock()
	defer e.lifecycleMu.Unlock()
	e.stop()
}

func (e *Engine) stop() {
	e.mu.Lock()
	cancel := e.cancel
	e.cancel = nil
	e.mu.Unlock()
	if cancel != nil {
		cancel()
		e.wg.Wait()
	}
	e.mu.Lock()
	e.running = false
	e.mu.Unlock()
}

func (e *Engine) Status() Status {
	configs := e.configs.Configs()
	out := Status{Running: false, Configs: make(map[string]ConfigStatus, len(configs))}
	e.mu.Lock()
	out.Running = e.running
	for id, status := range e.status {
		out.Configs[id] = *status
	}
	e.mu.Unlock()

	for _, cfg := range configs {
		status := out.Configs[cfg.ID]
		stats, err := e.uploads.Stats(context.Background(), cfg.ID)
		if err != nil {
			if status.RuntimeError == "" {
				status.RuntimeError = "Could not read queue status: " + err.Error()
			}
		} else {
			status.Queue = stats
		}
		out.Configs[cfg.ID] = status
	}
	return out
}

func (e *Engine) RetryConfig(configID string) error {
	if err := e.uploads.RetryConfig(context.Background(), configID); err != nil {
		return err
	}
	return e.Reload()
}

func (e *Engine) buildProvider(ctx context.Context, cfg config.Config, oauth oauthconfig.Client) (provider.Provider, error) {
	token, err := e.credentials.Load(cfg.ID)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, errors.New("Google Drive is not connected")
		}
		return nil, fmt.Errorf("load Google Drive credentials: %w", err)
	}
	client, err := drive.New(ctx, oauth.ClientID, oauth.ClientSecret, token)
	if err != nil {
		return nil, err
	}
	return client, nil
}

func (e *Engine) worker(
	ctx context.Context,
	activeConfigIDs []string,
	providers map[string]provider.Provider,
	wake <-chan struct{},
) {
	for {
		if ctx.Err() != nil {
			return
		}
		job, err := e.uploads.ClaimNext(ctx, activeConfigIDs, time.Now())
		if err != nil {
			if !errors.Is(err, sql.ErrNoRows) && ctx.Err() == nil {
				e.logger.Error("claim upload", "error", err)
			}
			timer := time.NewTimer(workerPollPeriod)
			select {
			case <-ctx.Done():
				timer.Stop()
				return
			case <-wake:
				timer.Stop()
			case <-timer.C:
			}
			continue
		}
		e.process(ctx, job, providers[job.ConfigID])
	}
}

func (e *Engine) process(ctx context.Context, job store.Job, prov provider.Provider) {
	if prov == nil {
		_ = e.uploads.MarkRetry(context.Background(), job, "cloud provider is not available", time.Now().Add(time.Minute))
		return
	}
	if _, err := os.Stat(job.LocalPath); err != nil {
		if errors.Is(err, os.ErrNotExist) {
			message := "source file is no longer available"
			_ = e.uploads.MarkCanceled(context.Background(), job, message)
			e.logger.Warn("upload canceled", "path", job.LocalPath, "reason", message)
			return
		}
		message := "cannot access source file: " + err.Error()
		next := time.Now().Add(retryDelay(job.Attempts))
		_ = e.uploads.MarkRetry(context.Background(), job, message, next)
		e.logger.Warn("source file is temporarily inaccessible", "path", job.LocalPath, "next", next, "error", err)
		return
	}
	cfg, ok := e.configs.Config(job.ConfigID)
	if !ok || !cfg.Enabled {
		_ = e.uploads.MarkCanceled(context.Background(), job, "configuration was disabled or removed")
		return
	}

	e.logger.Info("uploading", "path", job.RelativePath, "config", job.ConfigID, "attempt", job.Attempts)
	result, err := prov.Upload(ctx, provider.UploadRequest{
		LocalPath:    job.LocalPath,
		RelativePath: job.RelativePath,
		RemoteRoot:   cfg.RemoteRoot,
		RemoteFileID: job.RemoteFileID,
	})
	if err == nil {
		if markErr := e.uploads.MarkSuccess(ctx, job, result.RemoteFileID); markErr != nil {
			e.logger.Error("record upload success", "path", job.LocalPath, "error", markErr)
			e.setRuntimeError(cfg.ID, "Upload succeeded but its queue state could not be saved: "+markErr.Error())
			return
		}
		e.logger.Info("uploaded", "path", job.RelativePath, "config", cfg.ID)
		return
	}

	if ctx.Err() != nil {
		retryCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = e.uploads.MarkRetry(retryCtx, job, "upload interrupted by application shutdown", time.Now().Add(time.Minute))
		cancel()
		return
	}

	switch provider.KindOf(err) {
	case provider.KindPermanent:
		_ = e.uploads.MarkFailed(ctx, job, err.Error())
		e.logger.Error("upload failed permanently", "path", job.LocalPath, "error", err)
		e.setRuntimeError(cfg.ID, err.Error())
	case provider.KindAuthRequired:
		next := time.Now().Add(10 * time.Minute)
		_ = e.uploads.MarkRetry(ctx, job, err.Error(), next)
		e.logger.Warn("upload requires authorization", "path", job.LocalPath, "error", err)
		e.setRuntimeError(cfg.ID, "Google Drive needs to be reconnected: "+err.Error())
	default:
		next := time.Now().Add(retryDelay(job.Attempts))
		_ = e.uploads.MarkRetry(ctx, job, err.Error(), next)
		e.logger.Warn("upload failed; will retry", "path", job.LocalPath, "attempt", job.Attempts, "next", next, "error", err)
	}
}

func (e *Engine) scanLoop(ctx context.Context, cfg config.Config, wake chan struct{}) {
	scan := func() {
		started := time.Now()
		count := 0
		err := files.Walk(ctx, cfg.LocalRoot, cfg, func(localPath, relativePath string) error {
			fingerprint, stable, err := files.FingerprintIfStable(localPath, 2*time.Second)
			if err != nil {
				return err
			}
			if !stable {
				return nil
			}
			if err := e.uploads.Enqueue(ctx, cfg.ID, localPath, relativePath, fingerprint); err != nil {
				return err
			}
			count++
			return nil
		}, func(err error) {
			if ctx.Err() == nil {
				e.logger.Warn("reconciliation scan", "config", cfg.ID, "error", err)
			}
		})
		if err != nil && ctx.Err() == nil {
			e.logger.Warn("reconciliation scan stopped", "config", cfg.ID, "error", err)
			e.setRuntimeError(cfg.ID, "Filesystem scan failed: "+err.Error())
		} else if ctx.Err() == nil {
			e.logger.Info("reconciliation scan complete", "config", cfg.ID, "files", count, "duration", time.Since(started))
		}
		e.notify(wake)
	}

	scan()
	ticker := time.NewTicker(scanInterval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			scan()
		}
	}
}

func (e *Engine) watcherActive(configID string, active bool) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if status := e.status[configID]; status != nil {
		status.WatcherActive = active
	}
}

func (e *Engine) setRuntimeError(configID, message string) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if configID == "" {
		for _, status := range e.status {
			if status.RuntimeError == "" {
				status.RuntimeError = message
			}
		}
		return
	}
	if status := e.status[configID]; status != nil {
		status.RuntimeError = message
	}
}

func (e *Engine) notify(wake chan struct{}) {
	select {
	case wake <- struct{}{}:
	default:
	}
}

func retryDelay(attempts int) time.Duration {
	if attempts < 1 {
		attempts = 1
	}
	if attempts > 7 {
		attempts = 7
	}
	base := 5 * time.Second * time.Duration(1<<(attempts-1))
	max := 10 * time.Minute
	if base > max {
		base = max
	}
	jitter := time.Duration(rand.Int64N(int64(base / 4)))
	return base + jitter
}
