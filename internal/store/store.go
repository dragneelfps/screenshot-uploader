// Package store persists upload jobs so restarts, crashes, and event storms do
// not lose work or create duplicate uploads.
package store

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

type State string

const (
	StateQueued    State = "queued"
	StateUploading State = "uploading"
	StateUploaded  State = "uploaded"
	StateRetryWait State = "retry_wait"
	StateFailed    State = "failed"
	StateCanceled  State = "canceled"
)

type Job struct {
	ID            int64
	ConfigID      string
	LocalPath     string
	RelativePath  string
	Fingerprint   string
	State         State
	RemoteFileID  string
	Attempts      int
	NextAttemptAt time.Time
	LastError     string
	CreatedAt     time.Time
	UpdatedAt     time.Time
}

type Stats struct {
	Queued      int
	Uploading   int
	Uploaded    int
	RetryWait   int
	Failed      int
	Canceled    int
	LastError   string
	LastSuccess time.Time
}

type Store struct {
	db *sql.DB
}

func Open(dbPath string) (*Store, error) {
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o700); err != nil {
		return nil, fmt.Errorf("create database directory: %w", err)
	}
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		return nil, fmt.Errorf("open upload database: %w", err)
	}
	// One connection keeps the simple claim-and-update protocol race-free while
	// still allowing concurrent callers to queue work.
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)
	s := &Store{db: db}
	if _, err := db.Exec(`
		PRAGMA busy_timeout = 5000;
		PRAGMA journal_mode = WAL;
		PRAGMA synchronous = NORMAL;
		CREATE TABLE IF NOT EXISTS uploads (
			id INTEGER PRIMARY KEY AUTOINCREMENT,
			config_id TEXT NOT NULL,
			local_path TEXT NOT NULL,
			relative_path TEXT NOT NULL,
			fingerprint TEXT NOT NULL,
			state TEXT NOT NULL,
			remote_file_id TEXT NOT NULL DEFAULT '',
			attempts INTEGER NOT NULL DEFAULT 0,
			next_attempt_at INTEGER NOT NULL DEFAULT 0,
			last_error TEXT NOT NULL DEFAULT '',
			created_at INTEGER NOT NULL,
			updated_at INTEGER NOT NULL,
			UNIQUE(config_id, relative_path)
		);
		CREATE INDEX IF NOT EXISTS idx_uploads_ready
			ON uploads(state, next_attempt_at);
		CREATE INDEX IF NOT EXISTS idx_uploads_config
			ON uploads(config_id, state);
	`); err != nil {
		db.Close()
		return nil, fmt.Errorf("initialize upload database: %w", err)
	}
	return s, nil
}

func (s *Store) Close() error { return s.db.Close() }

// RecoverInterrupted requeues uploads that were active when the process stopped.
func (s *Store) RecoverInterrupted(ctx context.Context) error {
	_, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, updated_at = ?
		WHERE state = ?`,
		StateQueued, time.Now().Unix(), StateUploading)
	if err != nil {
		return fmt.Errorf("recover interrupted uploads: %w", err)
	}
	return nil
}

// Enqueue records a discovered file. It is idempotent for unchanged content and
// replaces a completed fingerprint when the file changes. The upsert is atomic so
// simultaneous watcher and scan discoveries cannot race.
func (s *Store) Enqueue(ctx context.Context, configID, localPath, relativePath, fingerprint string) error {
	now := time.Now().UTC()
	_, err := s.db.ExecContext(ctx, `
		INSERT INTO uploads(
			config_id, local_path, relative_path, fingerprint, state,
			created_at, updated_at
		) VALUES (?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(config_id, relative_path) DO UPDATE SET
			local_path = excluded.local_path,
			fingerprint = excluded.fingerprint,
			state = CASE
				WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.state
				ELSE ?
			END,
			attempts = CASE
				WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.attempts
				ELSE 0
			END,
			next_attempt_at = CASE
				WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.next_attempt_at
				ELSE 0
			END,
			last_error = CASE
				WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.last_error
				ELSE ''
			END,
			updated_at = CASE
				WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.updated_at
				ELSE excluded.updated_at
			END
		WHERE uploads.fingerprint <> excluded.fingerprint
			OR uploads.local_path <> excluded.local_path
			OR uploads.state = 'canceled'`,
		configID, localPath, relativePath, fingerprint, StateQueued,
		now.Unix(), now.Unix(), StateQueued)
	if err != nil {
		return fmt.Errorf("upsert upload job: %w", err)
	}
	return nil
}

// ClaimNext atomically reserves one due job belonging to an active config.
func (s *Store) ClaimNext(ctx context.Context, activeConfigIDs []string, now time.Time) (Job, error) {
	if len(activeConfigIDs) == 0 {
		return Job{}, sql.ErrNoRows
	}
	placeholders := strings.TrimSuffix(strings.Repeat("?,", len(activeConfigIDs)), ",")
	args := make([]any, 0, len(activeConfigIDs)+1)
	for _, id := range activeConfigIDs {
		args = append(args, id)
	}
	args = append(args, now.Unix())

	query := fmt.Sprintf(`
		SELECT id, config_id, local_path, relative_path, fingerprint, state,
			remote_file_id, attempts, next_attempt_at, last_error,
			created_at, updated_at
		FROM uploads
		WHERE state IN (?, ?) AND config_id IN (%s) AND next_attempt_at <= ?
		ORDER BY id
		LIMIT 1`, placeholders)
	// Place the states before the dynamic config IDs to match the SQL order.
	queryArgs := []any{string(StateQueued), string(StateRetryWait)}
	queryArgs = append(queryArgs, args...)

	var job Job
	var nextAttempt, created, updated int64
	err := s.db.QueryRowContext(ctx, query, queryArgs...).Scan(
		&job.ID, &job.ConfigID, &job.LocalPath, &job.RelativePath,
		&job.Fingerprint, &job.State, &job.RemoteFileID, &job.Attempts,
		&nextAttempt, &job.LastError, &created, &updated,
	)
	if err != nil {
		return Job{}, err
	}

	res, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, attempts = attempts + 1, updated_at = ?
		WHERE id = ? AND fingerprint = ? AND state IN (?, ?)`,
		StateUploading, time.Now().Unix(), job.ID, job.Fingerprint,
		StateQueued, StateRetryWait)
	if err != nil {
		return Job{}, fmt.Errorf("reserve upload job: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return Job{}, err
	}
	if affected == 0 {
		// Another worker won the race. The caller can immediately poll again.
		return Job{}, sql.ErrNoRows
	}
	job.State = StateUploading
	job.Attempts++
	job.NextAttemptAt = time.Unix(nextAttempt, 0)
	job.CreatedAt = time.Unix(created, 0)
	job.UpdatedAt = time.Now().UTC()
	return job, nil
}

// MarkSuccess records a completed upload. If the local file changed while the
// upload was running, its remote ID is retained but the job stays queued.
func (s *Store) MarkSuccess(ctx context.Context, job Job, remoteFileID string) error {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	now := time.Now().Unix()
	if remoteFileID != "" {
		if _, err := tx.ExecContext(ctx, `
			UPDATE uploads SET remote_file_id = ?, updated_at = ? WHERE id = ?`,
			remoteFileID, now, job.ID); err != nil {
			return err
		}
	}
	_, err = tx.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, attempts = 0, next_attempt_at = 0, last_error = '', updated_at = ?
		WHERE id = ? AND fingerprint = ? AND state = ?`,
		StateUploaded, now, job.ID, job.Fingerprint, StateUploading)
	if err != nil {
		return err
	}
	return tx.Commit()
}

func (s *Store) MarkRetry(ctx context.Context, job Job, message string, next time.Time) error {
	_, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, next_attempt_at = ?, last_error = ?, updated_at = ?
		WHERE id = ? AND fingerprint = ? AND state = ?`,
		StateRetryWait, next.UTC().Unix(), message, time.Now().Unix(),
		job.ID, job.Fingerprint, StateUploading)
	return err
}

func (s *Store) MarkFailed(ctx context.Context, job Job, message string) error {
	_, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, last_error = ?, updated_at = ?
		WHERE id = ? AND fingerprint = ? AND state = ?`,
		StateFailed, message, time.Now().Unix(),
		job.ID, job.Fingerprint, StateUploading)
	return err
}

func (s *Store) MarkCanceled(ctx context.Context, job Job, message string) error {
	_, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, last_error = ?, updated_at = ?
		WHERE id = ? AND fingerprint = ? AND state = ?`,
		StateCanceled, message, time.Now().Unix(),
		job.ID, job.Fingerprint, StateUploading)
	return err
}

func (s *Store) RetryConfig(ctx context.Context, configID string) error {
	_, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, attempts = 0, next_attempt_at = 0, last_error = '', updated_at = ?
		WHERE config_id = ? AND state IN (?, ?)`,
		StateQueued, time.Now().Unix(), configID, StateRetryWait, StateFailed)
	return err
}

func (s *Store) RetryJob(ctx context.Context, id int64) error {
	_, err := s.db.ExecContext(ctx, `
		UPDATE uploads
		SET state = ?, attempts = 0, next_attempt_at = 0, last_error = '', updated_at = ?
		WHERE id = ? AND state IN (?, ?)`,
		StateQueued, time.Now().Unix(), id, StateRetryWait, StateFailed)
	return err
}

func (s *Store) DeleteConfig(ctx context.Context, configID string) error {
	_, err := s.db.ExecContext(ctx, `DELETE FROM uploads WHERE config_id = ?`, configID)
	return err
}

func (s *Store) Stats(ctx context.Context, configID string) (Stats, error) {
	rows, err := s.db.QueryContext(ctx, `
		SELECT state, COUNT(*) FROM uploads WHERE config_id = ? GROUP BY state`,
		configID)
	if err != nil {
		return Stats{}, err
	}
	defer rows.Close()
	var stats Stats
	for rows.Next() {
		var state State
		var count int
		if err := rows.Scan(&state, &count); err != nil {
			return Stats{}, err
		}
		switch state {
		case StateQueued:
			stats.Queued = count
		case StateUploading:
			stats.Uploading = count
		case StateUploaded:
			stats.Uploaded = count
		case StateRetryWait:
			stats.RetryWait = count
		case StateFailed:
			stats.Failed = count
		case StateCanceled:
			stats.Canceled = count
		}
	}
	if err := rows.Err(); err != nil {
		return Stats{}, err
	}
	err = s.db.QueryRowContext(ctx, `
		SELECT last_error FROM uploads
		WHERE config_id = ? AND last_error <> ''
		ORDER BY updated_at DESC LIMIT 1`, configID).Scan(&stats.LastError)
	if errors.Is(err, sql.ErrNoRows) {
		err = nil
	}
	if err != nil {
		return Stats{}, err
	}
	var lastSuccess int64
	scanErr := s.db.QueryRowContext(ctx, `
		SELECT COALESCE(MAX(updated_at), 0) FROM uploads
		WHERE config_id = ? AND state = ?`, configID, StateUploaded).Scan(&lastSuccess)
	if scanErr != nil {
		return Stats{}, scanErr
	}
	if lastSuccess > 0 {
		stats.LastSuccess = time.Unix(lastSuccess, 0)
	}
	return stats, nil
}
