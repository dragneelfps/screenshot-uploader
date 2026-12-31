package store

import (
	"context"
	"database/sql"
	"errors"
	"path/filepath"
	"sync"
	"testing"
	"time"
)

func openTestStore(t *testing.T) *Store {
	t.Helper()
	s, err := Open(filepath.Join(t.TempDir(), "uploads.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = s.Close() })
	return s
}

func TestEnqueueClaimAndUploadLifecycle(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	if err := s.Enqueue(ctx, "config-a", "/tmp/a.png", "a.png", "fp-1"); err != nil {
		t.Fatal(err)
	}
	if err := s.Enqueue(ctx, "config-a", "/tmp/a.png", "a.png", "fp-1"); err != nil {
		t.Fatal(err)
	}
	stats, err := s.Stats(ctx, "config-a")
	if err != nil {
		t.Fatal(err)
	}
	if stats.Queued != 1 {
		t.Fatalf("queued = %d, want 1", stats.Queued)
	}

	job, err := s.ClaimNext(ctx, []string{"config-a"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if job.Fingerprint != "fp-1" || job.Attempts != 1 || job.State != StateUploading {
		t.Fatalf("unexpected claimed job: %#v", job)
	}
	if _, err := s.ClaimNext(ctx, []string{"config-a"}, time.Now()); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("second claim error = %v, want ErrNoRows", err)
	}
	if err := s.MarkSuccess(ctx, job, "drive-file-1"); err != nil {
		t.Fatal(err)
	}
	stats, err = s.Stats(ctx, "config-a")
	if err != nil {
		t.Fatal(err)
	}
	if stats.Uploaded != 1 || stats.Queued != 0 || stats.LastSuccess.IsZero() {
		t.Fatalf("unexpected stats after success: %#v", stats)
	}

	// A duplicate discovery of unchanged content must not enqueue again.
	if err := s.Enqueue(ctx, "config-a", "/tmp/a.png", "a.png", "fp-1"); err != nil {
		t.Fatal(err)
	}
	if stats, _ = s.Stats(ctx, "config-a"); stats.Queued != 0 {
		t.Fatalf("unchanged content requeued: %#v", stats)
	}

	// New content is queued and retains the remote file identity.
	if err := s.Enqueue(ctx, "config-a", "/tmp/a.png", "a.png", "fp-2"); err != nil {
		t.Fatal(err)
	}
	job2, err := s.ClaimNext(ctx, []string{"config-a"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if job2.Fingerprint != "fp-2" || job2.RemoteFileID != "drive-file-1" {
		t.Fatalf("unexpected updated job: %#v", job2)
	}
}

func TestConcurrentEnqueueIsIdempotent(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	var wg sync.WaitGroup
	errs := make(chan error, 20)
	for range 20 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			errs <- s.Enqueue(ctx, "cfg", "/tmp/a.png", "a.png", "same")
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		if err != nil {
			t.Fatal(err)
		}
	}
	stats, err := s.Stats(ctx, "cfg")
	if err != nil {
		t.Fatal(err)
	}
	if stats.Queued != 1 {
		t.Fatalf("queued = %d, want 1", stats.Queued)
	}
}

func TestClaimOnlyUsesActiveConfigurations(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	if err := s.Enqueue(ctx, "other", "/tmp/b.png", "b.png", "fp"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.ClaimNext(ctx, []string{"active"}, time.Now()); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("claim for unrelated config error = %v", err)
	}
	if _, err := s.ClaimNext(ctx, nil, time.Now()); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("claim with no active configs error = %v", err)
	}
}

func TestChangedFileDuringUploadRemainsQueued(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	if err := s.Enqueue(ctx, "cfg", "/tmp/a.png", "a.png", "old"); err != nil {
		t.Fatal(err)
	}
	job, err := s.ClaimNext(ctx, []string{"cfg"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if err := s.Enqueue(ctx, "cfg", "/tmp/a.png", "a.png", "new"); err != nil {
		t.Fatal(err)
	}
	if err := s.MarkSuccess(ctx, job, "remote-id"); err != nil {
		t.Fatal(err)
	}
	stats, err := s.Stats(ctx, "cfg")
	if err != nil {
		t.Fatal(err)
	}
	if stats.Uploaded != 0 || stats.Queued != 1 {
		t.Fatalf("changed upload should remain queued: %#v", stats)
	}
	next, err := s.ClaimNext(ctx, []string{"cfg"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if next.Fingerprint != "new" || next.RemoteFileID != "remote-id" {
		t.Fatalf("next job = %#v", next)
	}
}

func TestCanceledFileIsQueuedAgainWhenItReappears(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	if err := s.Enqueue(ctx, "cfg", "/tmp/a.png", "a.png", "fp"); err != nil {
		t.Fatal(err)
	}
	job, err := s.ClaimNext(ctx, []string{"cfg"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if err := s.MarkCanceled(ctx, job, "source file is no longer available"); err != nil {
		t.Fatal(err)
	}
	if err := s.Enqueue(ctx, "cfg", "/tmp/a.png", "a.png", "fp"); err != nil {
		t.Fatal(err)
	}
	stats, err := s.Stats(ctx, "cfg")
	if err != nil {
		t.Fatal(err)
	}
	if stats.Queued != 1 || stats.Canceled != 0 {
		t.Fatalf("canceled file was not requeued: %#v", stats)
	}
}

func TestRetryAndRecovery(t *testing.T) {
	ctx := context.Background()
	s := openTestStore(t)
	if err := s.Enqueue(ctx, "cfg", "/tmp/a.png", "a.png", "fp"); err != nil {
		t.Fatal(err)
	}
	job, err := s.ClaimNext(ctx, []string{"cfg"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if err := s.MarkRetry(ctx, job, "network unavailable", time.Now().Add(time.Hour)); err != nil {
		t.Fatal(err)
	}
	if _, err := s.ClaimNext(ctx, []string{"cfg"}, time.Now()); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("future retry was claimed: %v", err)
	}
	if err := s.RetryConfig(ctx, "cfg"); err != nil {
		t.Fatal(err)
	}
	job, err = s.ClaimNext(ctx, []string{"cfg"}, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if job.Attempts != 1 {
		t.Fatalf("retry reset attempts = %d", job.Attempts)
	}
	if err := s.RecoverInterrupted(ctx); err != nil {
		t.Fatal(err)
	}
	stats, err := s.Stats(ctx, "cfg")
	if err != nil {
		t.Fatal(err)
	}
	if stats.Queued != 1 || stats.Uploading != 0 {
		t.Fatalf("recovery stats = %#v", stats)
	}
}
