use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;

const STATE_QUEUED: &str = "queued";
const STATE_UPLOADING: &str = "uploading";
const STATE_UPLOADED: &str = "uploaded";
const STATE_RETRY_WAIT: &str = "retry_wait";
const STATE_FAILED: &str = "failed";
const STATE_CANCELED: &str = "canceled";
const READ_CONNECTIONS: usize = 2;
const RECENT_ACTIVITY_SQL: &str = r#"
    SELECT id, config_id, relative_path, state, attempts, last_error, updated_at, bytes_total,
           source_missing
    FROM uploads
    WHERE history_hidden = 0
    ORDER BY CASE state
        WHEN 'uploading' THEN 0
        WHEN 'retry_wait' THEN 1
        WHEN 'failed' THEN 2
        WHEN 'queued' THEN 3
        WHEN 'canceled' THEN 4
        ELSE 5
    END, updated_at DESC, id DESC
    LIMIT ?1
"#;
const GROUPED_STATS_SQL: &str = r#"
    SELECT u.config_id,
           SUM(CASE WHEN u.state = 'queued' THEN 1 ELSE 0 END),
           SUM(CASE WHEN u.state = 'uploading' THEN 1 ELSE 0 END),
           SUM(CASE WHEN u.state = 'uploaded' THEN 1 ELSE 0 END),
           SUM(CASE WHEN u.state = 'retry_wait' THEN 1 ELSE 0 END),
           SUM(CASE WHEN u.state = 'failed' THEN 1 ELSE 0 END),
           SUM(CASE WHEN u.state = 'canceled' THEN 1 ELSE 0 END),
           MAX(CASE WHEN u.state = 'uploaded' THEN u.updated_at ELSE 0 END),
           (SELECT u2.last_error FROM uploads u2
             WHERE u2.config_id = u.config_id
               AND u2.history_hidden = 0
               AND u2.last_error <> ''
             ORDER BY u2.updated_at DESC, u2.id DESC
             LIMIT 1)
    FROM uploads u
    WHERE u.history_hidden = 0
    GROUP BY u.config_id
"#;
pub const SOURCE_MISSING_MESSAGE: &str = "source file is no longer available";

#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub config_id: String,
    pub local_path: String,
    pub relative_path: String,
    pub fingerprint: String,
    pub remote_file_id: String,
    pub attempts: i64,
    pub md5: String,
    pub pregenerated_id: String,
    pub session_uri: String,
    pub session_size: u64,
    pub session_remote_id: String,
    pub lease_id: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueStats {
    pub queued: i64,
    pub uploading: i64,
    pub uploaded: i64,
    pub retry_wait: i64,
    pub failed: i64,
    pub canceled: i64,
    pub last_error: Option<String>,
    pub last_success: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityCounts {
    pub total: i64,
    pub queued: i64,
    pub uploading: i64,
    pub uploaded: i64,
    pub retry_wait: i64,
    pub failed: i64,
    pub canceled: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadRecord {
    pub id: i64,
    pub config_id: String,
    pub relative_path: String,
    pub state: String,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub bytes_total: u64,
    pub source_missing: bool,
}

#[derive(Debug, Clone)]
pub struct GalleryRecord {
    pub id: i64,
    pub config_id: String,
    pub relative_path: String,
    pub state: String,
    pub bytes_total: u64,
    pub last_error: Option<String>,
    pub remote_file_id: String,
    pub remote_root: String,
    pub updated_at: DateTime<Utc>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub image_created_at: Option<DateTime<Utc>>,
    pub file_modified_at: Option<DateTime<Utc>>,
    pub file_size: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GalleryMetadataCandidate {
    pub id: i64,
    pub local_path: String,
    pub fingerprint: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct GalleryMetadataUpdate {
    pub id: i64,
    pub fingerprint: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub image_created_at: i64,
    pub file_modified_at: Option<i64>,
    pub file_size: i64,
}

#[derive(Debug, Clone)]
pub struct ScanUpdate {
    pub local_path: String,
    pub relative_path: String,
    pub fingerprint: String,
    pub md5: String,
    pub fingerprint_size: Option<i64>,
    pub fingerprint_modified_ns: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanSnapshotRow {
    pub fingerprint_size: Option<i64>,
    pub fingerprint_modified_ns: Option<i64>,
    pub state: String,
    pub source_missing: bool,
}

impl ScanSnapshotRow {
    pub fn is_unchanged(&self, size: i64, modified_ns: Option<i64>) -> bool {
        self.state != STATE_CANCELED
            && !self.source_missing
            && self.fingerprint_size == Some(size)
            && self.fingerprint_modified_ns.is_some()
            && self.fingerprint_modified_ns == modified_ns
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountRecord {
    pub permission_id: String,
    pub email: String,
    pub display_name: String,
    pub auth_status: String,
    pub storage_limit: Option<u64>,
    pub storage_usage: Option<u64>,
}

const UPSERT_UPLOAD_SQL: &str = r#"
    INSERT INTO uploads(
        config_id, local_path, relative_path, fingerprint, md5, state,
        account_id, remote_root, fingerprint_size, fingerprint_modified_ns,
        created_at, updated_at
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?12, ?13, ?9, ?10)
    ON CONFLICT(config_id, relative_path) DO UPDATE SET
        local_path = excluded.local_path,
        fingerprint = excluded.fingerprint,
        md5 = excluded.md5,
        account_id = excluded.account_id,
        remote_root = excluded.remote_root,
        source_missing = 0,
        remote_file_id = CASE
            WHEN uploads.source_missing = 1 AND uploads.fingerprint <> excluded.fingerprint THEN ''
            ELSE uploads.remote_file_id
        END,
        fingerprint_size = excluded.fingerprint_size,
        fingerprint_modified_ns = excluded.fingerprint_modified_ns,
        state = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.state
            ELSE ?11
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
        pregenerated_id = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.pregenerated_id
            ELSE ''
        END,
        session_uri = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.session_uri
            ELSE ''
        END,
        session_size = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.session_size
            ELSE 0
        END,
        session_remote_id = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.session_remote_id
            ELSE ''
        END,
        history_hidden = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.history_hidden
            ELSE 0
        END,
        width = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.local_path = excluded.local_path THEN uploads.width
            ELSE NULL
        END,
        height = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.local_path = excluded.local_path THEN uploads.height
            ELSE NULL
        END,
        image_created_at = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.local_path = excluded.local_path THEN uploads.image_created_at
            ELSE NULL
        END,
        file_modified_at = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.local_path = excluded.local_path THEN uploads.file_modified_at
            ELSE NULL
        END,
        file_size = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.local_path = excluded.local_path THEN uploads.file_size
            ELSE NULL
        END,
        updated_at = CASE
            WHEN uploads.fingerprint = excluded.fingerprint AND uploads.state <> 'canceled' THEN uploads.updated_at
            ELSE excluded.updated_at
        END
    WHERE uploads.fingerprint <> excluded.fingerprint
        OR uploads.local_path <> excluded.local_path
        OR uploads.state = 'canceled'
        OR uploads.source_missing = 1
        OR uploads.fingerprint_size IS NOT excluded.fingerprint_size
        OR uploads.fingerprint_modified_ns IS NOT excluded.fingerprint_modified_ns
    "#;

#[allow(clippy::too_many_arguments)]
fn execute_upsert(
    stmt: &mut rusqlite::Statement<'_>,
    config_id: &str,
    account_id: &str,
    remote_root: &str,
    update: &ScanUpdate,
    now: i64,
) -> rusqlite::Result<usize> {
    stmt.execute(params![
        config_id,
        &update.local_path,
        &update.relative_path,
        &update.fingerprint,
        &update.md5,
        STATE_QUEUED,
        account_id,
        remote_root,
        now,
        now,
        STATE_QUEUED,
        update.fingerprint_size,
        update.fingerprint_modified_ns,
    ])
}

pub struct UploadStore {
    conn: Mutex<Connection>,
    reads: Vec<Mutex<Connection>>,
    next_read: AtomicUsize,
    folder_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

enum ReadConnectionGuard<'a> {
    Pool(MutexGuard<'a, Connection>),
    Write(MutexGuard<'a, Connection>),
}

impl std::ops::Deref for ReadConnectionGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            Self::Pool(guard) => guard,
            Self::Write(guard) => guard,
        }
    }
}

impl UploadStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS uploads (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                config_id TEXT NOT NULL,
                local_path TEXT NOT NULL,
                relative_path TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                md5 TEXT NOT NULL DEFAULT '',
                state TEXT NOT NULL,
                remote_file_id TEXT NOT NULL DEFAULT '',
                pregenerated_id TEXT NOT NULL DEFAULT '',
                session_uri TEXT NOT NULL DEFAULT '',
                session_size INTEGER NOT NULL DEFAULT 0,
                session_remote_id TEXT NOT NULL DEFAULT '',
                lease_id INTEGER NOT NULL DEFAULT 0,
                account_id TEXT NOT NULL DEFAULT '',
                remote_root TEXT NOT NULL DEFAULT '',
                attempts INTEGER NOT NULL DEFAULT 0,
                next_attempt_at INTEGER NOT NULL DEFAULT 0,
                last_error TEXT NOT NULL DEFAULT '',
                bytes_total INTEGER NOT NULL DEFAULT 0,
                history_hidden INTEGER NOT NULL DEFAULT 0,
                source_missing INTEGER NOT NULL DEFAULT 0,
                width INTEGER,
                height INTEGER,
                image_created_at INTEGER,
                file_modified_at INTEGER,
                file_size INTEGER,
                fingerprint_size INTEGER,
                fingerprint_modified_ns INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                UNIQUE(config_id, relative_path)
            );
            CREATE INDEX IF NOT EXISTS idx_uploads_ready ON uploads(state, next_attempt_at);
            CREATE INDEX IF NOT EXISTS idx_uploads_config ON uploads(config_id, state);
            CREATE TABLE IF NOT EXISTS remote_folders (
                account_id TEXT NOT NULL,
                parent_folder_id TEXT NOT NULL,
                name TEXT NOT NULL,
                folder_id TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY(account_id, parent_folder_id, name)
            );
            CREATE TABLE IF NOT EXISTS accounts (
                permission_id TEXT PRIMARY KEY,
                email TEXT NOT NULL DEFAULT '',
                display_name TEXT NOT NULL DEFAULT '',
                auth_status TEXT NOT NULL DEFAULT 'connected',
                storage_limit INTEGER,
                storage_usage INTEGER,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS baseline_files (
                config_id TEXT NOT NULL,
                relative_path TEXT NOT NULL,
                size INTEGER NOT NULL,
                modified_ms INTEGER NOT NULL,
                PRIMARY KEY(config_id, relative_path)
            );
            "#,
        )
        .context("initialize upload database")?;
        // Existing databases predate these columns; ignore duplicate-column errors.
        for statement in [
            "ALTER TABLE uploads ADD COLUMN bytes_total INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE uploads ADD COLUMN md5 TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE uploads ADD COLUMN pregenerated_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE uploads ADD COLUMN session_uri TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE uploads ADD COLUMN session_size INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE uploads ADD COLUMN session_remote_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE uploads ADD COLUMN lease_id INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE uploads ADD COLUMN account_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE uploads ADD COLUMN remote_root TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE uploads ADD COLUMN history_hidden INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE uploads ADD COLUMN width INTEGER",
            "ALTER TABLE uploads ADD COLUMN height INTEGER",
            "ALTER TABLE uploads ADD COLUMN image_created_at INTEGER",
            "ALTER TABLE uploads ADD COLUMN file_modified_at INTEGER",
            "ALTER TABLE uploads ADD COLUMN file_size INTEGER",
            "ALTER TABLE uploads ADD COLUMN fingerprint_size INTEGER",
            "ALTER TABLE uploads ADD COLUMN fingerprint_modified_ns INTEGER",
            "ALTER TABLE uploads ADD COLUMN source_missing INTEGER NOT NULL DEFAULT 0",
        ] {
            let _ = conn.execute(statement, []);
        }
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_gallery \
             ON uploads(history_hidden, image_created_at, id)",
            [],
        );
        // Gallery pages order by capture time, not row ID, across the whole
        // visible dataset. Cover the filters and sort key in one index.
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_gallery_order \
             ON uploads(history_hidden, source_missing, image_created_at DESC, id DESC)",
            [],
        );
        // Activity and queue summaries filter hidden history and group or
        // order by state. Expression/partial indexes keep status polling from
        // scanning or sorting the whole upload table.
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_visible_state \
             ON uploads(history_hidden, state)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_stats \
             ON uploads(history_hidden, config_id, state, updated_at)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_last_error \
             ON uploads(config_id, updated_at DESC, id DESC) \
             WHERE history_hidden = 0 AND last_error <> ''",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_activity_order \
             ON uploads(history_hidden, \
                (CASE state \
                    WHEN 'uploading' THEN 0 \
                    WHEN 'retry_wait' THEN 1 \
                    WHEN 'failed' THEN 2 \
                    WHEN 'queued' THEN 3 \
                    WHEN 'canceled' THEN 4 \
                    ELSE 5 \
                END), updated_at DESC, id DESC)",
            [],
        );
        let in_memory =
            path == Path::new(":memory:") || path.to_string_lossy().starts_with("file::memory:");
        let mut reads = Vec::new();
        if !in_memory {
            for _ in 0..READ_CONNECTIONS {
                let read = Connection::open(path)
                    .with_context(|| format!("open read connection {}", path.display()))?;
                read.busy_timeout(Duration::from_secs(5))?;
                read.execute_batch("PRAGMA query_only = ON;")
                    .context("configure read-only upload database connection")?;
                reads.push(Mutex::new(read));
            }
        }
        Ok(Self {
            conn: Mutex::new(conn),
            reads,
            next_read: AtomicUsize::new(0),
            folder_locks: Mutex::new(HashMap::new()),
        })
    }

    fn write(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("upload database lock poisoned"))
    }

    fn read(&self) -> Result<ReadConnectionGuard<'_>> {
        if self.reads.is_empty() {
            return Ok(ReadConnectionGuard::Write(self.write()?));
        }
        let index = self.next_read.fetch_add(1, Ordering::Relaxed) % self.reads.len();
        let guard = self.reads[index]
            .lock()
            .map_err(|_| anyhow!("upload database read lock poisoned"))?;
        Ok(ReadConnectionGuard::Pool(guard))
    }

    pub fn folder_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .folder_locks
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn folder_cache_get(
        &self,
        account_id: &str,
        parent_folder_id: &str,
        name: &str,
    ) -> Result<Option<String>> {
        let conn = self.read()?;
        Ok(conn
            .query_row(
                "SELECT folder_id FROM remote_folders \
                 WHERE account_id = ?1 AND parent_folder_id = ?2 AND name = ?3",
                params![account_id, parent_folder_id, name],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn folder_cache_put(
        &self,
        account_id: &str,
        parent_folder_id: &str,
        name: &str,
        folder_id: &str,
    ) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "INSERT INTO remote_folders(account_id, parent_folder_id, name, folder_id, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(account_id, parent_folder_id, name) DO UPDATE SET \
                folder_id = excluded.folder_id, updated_at = excluded.updated_at",
            params![
                account_id,
                parent_folder_id,
                name,
                folder_id,
                Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    pub fn folder_cache_delete_if(
        &self,
        account_id: &str,
        parent_folder_id: &str,
        name: &str,
        expected_folder_id: &str,
    ) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "DELETE FROM remote_folders \
             WHERE account_id = ?1 AND parent_folder_id = ?2 AND name = ?3 AND folder_id = ?4",
            params![account_id, parent_folder_id, name, expected_folder_id],
        )?;
        Ok(changed > 0)
    }

    pub fn upsert_account(&self, account: &AccountRecord) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "INSERT INTO accounts(permission_id, email, display_name, auth_status, storage_limit, storage_usage, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(permission_id) DO UPDATE SET \
                email = excluded.email, display_name = excluded.display_name, \
                auth_status = excluded.auth_status, storage_limit = excluded.storage_limit, \
                storage_usage = excluded.storage_usage, updated_at = excluded.updated_at",
            params![
                account.permission_id,
                account.email,
                account.display_name,
                account.auth_status,
                account.storage_limit.map(|value| value as i64),
                account.storage_usage.map(|value| value as i64),
                Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    pub fn set_account_auth_status(&self, permission_id: &str, status: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "UPDATE accounts SET auth_status = ?1, updated_at = ?2 WHERE permission_id = ?3",
            params![status, Utc::now().timestamp(), permission_id],
        )?;
        Ok(())
    }

    pub fn mark_account_connected(&self, permission_id: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "UPDATE accounts SET auth_status = 'connected', updated_at = ?1 \
             WHERE permission_id = ?2 AND auth_status <> 'connected'",
            params![Utc::now().timestamp(), permission_id],
        )?;
        Ok(())
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountRecord>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached(
            "SELECT permission_id, email, display_name, auth_status, storage_limit, storage_usage \
             FROM accounts ORDER BY email COLLATE NOCASE, permission_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(AccountRecord {
                permission_id: row.get(0)?,
                email: row.get(1)?,
                display_name: row.get(2)?,
                auth_status: row.get(3)?,
                storage_limit: row
                    .get::<_, Option<i64>>(4)?
                    .filter(|value| *value >= 0)
                    .map(|value| value as u64),
                storage_usage: row
                    .get::<_, Option<i64>>(5)?
                    .filter(|value| *value >= 0)
                    .map(|value| value as u64),
            })
        })?;
        let mut accounts = Vec::new();
        for row in rows {
            accounts.push(row?);
        }
        Ok(accounts)
    }

    pub fn delete_account(&self, permission_id: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "DELETE FROM accounts WHERE permission_id = ?1",
            params![permission_id],
        )?;
        conn.execute(
            "DELETE FROM remote_folders WHERE account_id = ?1 OR account_id = ?2",
            params![permission_id, format!("account:{permission_id}")],
        )?;
        Ok(())
    }

    pub fn recover_interrupted(&self) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "UPDATE uploads SET state = ?1, lease_id = lease_id + 1, updated_at = ?2 WHERE state = ?3",
            params![STATE_QUEUED, Utc::now().timestamp(), STATE_UPLOADING],
        )?;
        Ok(())
    }

    /// Records a discovered file without fingerprint metadata. Used by tests;
    /// hashed production paths use `enqueue_with_fingerprint` or scan batching.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &self,
        config_id: &str,
        local_path: &str,
        relative_path: &str,
        fingerprint: &str,
        md5: &str,
        account_id: &str,
        remote_root: &str,
    ) -> Result<()> {
        self.enqueue_update(
            config_id,
            account_id,
            remote_root,
            &ScanUpdate {
                local_path: local_path.to_owned(),
                relative_path: relative_path.to_owned(),
                fingerprint: fingerprint.to_owned(),
                md5: md5.to_owned(),
                fingerprint_size: None,
                fingerprint_modified_ns: None,
            },
        )
    }

    /// Records a hashed file together with the size and mtime of the bytes that
    /// were fingerprinted so later reconciliation scans can skip unchanged rows.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_with_fingerprint(
        &self,
        config_id: &str,
        local_path: &str,
        relative_path: &str,
        fingerprint: &str,
        md5: &str,
        account_id: &str,
        remote_root: &str,
        fingerprint_size: i64,
        fingerprint_modified_ns: Option<i64>,
    ) -> Result<()> {
        self.enqueue_update(
            config_id,
            account_id,
            remote_root,
            &ScanUpdate {
                local_path: local_path.to_owned(),
                relative_path: relative_path.to_owned(),
                fingerprint: fingerprint.to_owned(),
                md5: md5.to_owned(),
                fingerprint_size: Some(fingerprint_size),
                fingerprint_modified_ns,
            },
        )
    }

    fn enqueue_update(
        &self,
        config_id: &str,
        account_id: &str,
        remote_root: &str,
        update: &ScanUpdate,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        let conn = self.write()?;
        let mut stmt = conn.prepare_cached(UPSERT_UPLOAD_SQL)?;
        execute_upsert(&mut stmt, config_id, account_id, remote_root, update, now)
            .context("upsert upload job")?;
        Ok(())
    }

    /// Applies all changed-file updates discovered by a scan in one transaction.
    pub fn apply_scan_updates(
        &self,
        config_id: &str,
        account_id: &str,
        remote_root: &str,
        updates: &[ScanUpdate],
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let now = Utc::now().timestamp();
        let mut conn = self.write()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(UPSERT_UPLOAD_SQL)?;
            for update in updates {
                execute_upsert(&mut stmt, config_id, account_id, remote_root, update, now)
                    .context("upsert upload job")?;
            }
        }
        tx.commit().context("commit scan updates")?;
        Ok(())
    }

    /// Reads the stored fingerprint metadata and state for every file tracked
    /// under one configuration so scans can skip unchanged files without
    /// per-file database queries.
    pub fn load_scan_snapshot(&self, config_id: &str) -> Result<HashMap<String, ScanSnapshotRow>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached(
            "SELECT relative_path, fingerprint_size, fingerprint_modified_ns, state, source_missing \
             FROM uploads WHERE config_id = ?1",
        )?;
        let rows = stmt.query_map(params![config_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                ScanSnapshotRow {
                    fingerprint_size: row.get(1)?,
                    fingerprint_modified_ns: row.get(2)?,
                    state: row.get(3)?,
                    source_missing: row.get(4)?,
                },
            ))
        })?;
        let mut snapshot = HashMap::new();
        for row in rows {
            let (relative_path, entry) = row?;
            snapshot.insert(relative_path, entry);
        }
        Ok(snapshot)
    }

    /// Reconciles tracked files that disappeared from a watched folder. This is
    /// strictly non-destructive: it never deletes upload rows, local files, or
    /// Google Drive files. Queued/retry jobs are canceled with a source-missing
    /// error and their resumable-session state is cleared; active uploads are
    /// left for the worker; uploaded/failed/canceled rows only gain the
    /// `source_missing` flag so the Gallery can hide them while preserving
    /// their Drive identity and history.
    pub fn mark_sources_missing(&self, config_id: &str, missing: &[String]) -> Result<usize> {
        if missing.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().timestamp();
        let mut conn = self.write()?;
        let tx = conn.transaction()?;
        let mut changed = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                r#"
                UPDATE uploads SET
                    source_missing = 1,
                    state = CASE WHEN state IN (?4, ?5) THEN ?6 ELSE state END,
                    last_error = CASE WHEN state IN (?4, ?5) THEN ?7 ELSE last_error END,
                    pregenerated_id = CASE WHEN state IN (?4, ?5) THEN '' ELSE pregenerated_id END,
                    session_uri = CASE WHEN state IN (?4, ?5) THEN '' ELSE session_uri END,
                    session_size = CASE WHEN state IN (?4, ?5) THEN 0 ELSE session_size END,
                    session_remote_id = CASE WHEN state IN (?4, ?5) THEN '' ELSE session_remote_id END,
                    updated_at = CASE WHEN state IN (?4, ?5) THEN ?8 ELSE updated_at END
                WHERE config_id = ?1
                    AND relative_path = ?2
                    AND state <> ?3
                    AND source_missing = 0
                "#,
            )?;
            for relative_path in missing {
                changed += stmt.execute(params![
                    config_id,
                    relative_path,
                    STATE_UPLOADING,
                    STATE_QUEUED,
                    STATE_RETRY_WAIT,
                    STATE_CANCELED,
                    SOURCE_MISSING_MESSAGE,
                    now,
                ])?;
            }
        }
        tx.commit()
            .context("commit source-missing reconciliation")?;
        Ok(changed)
    }

    pub fn claim_next(
        &self,
        active_config_ids: &[String],
        now: DateTime<Utc>,
    ) -> Result<Option<Job>> {
        if active_config_ids.is_empty() {
            return Ok(None);
        }
        let conn = self.write()?;
        let placeholders = vec!["?"; active_config_ids.len()].join(",");
        let sql = format!(
            "SELECT id, config_id, local_path, relative_path, fingerprint, remote_file_id, attempts, \
                    md5, pregenerated_id, session_uri, session_size, session_remote_id, lease_id \
             FROM uploads WHERE state IN (?, ?) AND config_id IN ({placeholders}) AND next_attempt_at <= ? \
             ORDER BY id LIMIT 1"
        );
        let mut values: Vec<Value> = vec![
            Value::Text(STATE_QUEUED.into()),
            Value::Text(STATE_RETRY_WAIT.into()),
        ];
        values.extend(active_config_ids.iter().cloned().map(Value::Text));
        values.push(Value::Integer(now.timestamp()));

        let candidate = conn
            .query_row(&sql, params_from_iter(values.iter()), |row| {
                Ok(Job {
                    id: row.get(0)?,
                    config_id: row.get(1)?,
                    local_path: row.get(2)?,
                    relative_path: row.get(3)?,
                    fingerprint: row.get(4)?,
                    remote_file_id: row.get(5)?,
                    attempts: row.get::<_, i64>(6)? + 1,
                    md5: row.get(7)?,
                    pregenerated_id: row.get(8)?,
                    session_uri: row.get(9)?,
                    session_size: row.get::<_, i64>(10)?.max(0) as u64,
                    session_remote_id: row.get(11)?,
                    lease_id: row.get::<_, i64>(12)?,
                })
            })
            .optional()?;
        let Some(mut job) = candidate else {
            return Ok(None);
        };
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, attempts = attempts + 1, lease_id = lease_id + 1, updated_at = ?2 \
             WHERE id = ?3 AND fingerprint = ?4 AND state IN (?5, ?6) AND lease_id = ?7",
            params![
                STATE_UPLOADING,
                Utc::now().timestamp(),
                job.id,
                job.fingerprint,
                STATE_QUEUED,
                STATE_RETRY_WAIT,
                job.lease_id
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        job.lease_id += 1;
        Ok(Some(job))
    }

    pub fn set_bytes_total(&self, job: &Job, bytes_total: u64) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET bytes_total = ?1 \
             WHERE id = ?2 AND fingerprint = ?3 AND lease_id = ?4 AND state = ?5",
            params![
                bytes_total as i64,
                job.id,
                job.fingerprint,
                job.lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn set_pregenerated_id(
        &self,
        job_id: i64,
        lease_id: i64,
        pregenerated_id: &str,
    ) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET pregenerated_id = ?1 \
             WHERE id = ?2 AND lease_id = ?3 AND state = ?4",
            params![pregenerated_id, job_id, lease_id, STATE_UPLOADING],
        )?;
        Ok(changed > 0)
    }

    pub fn set_session(
        &self,
        job_id: i64,
        lease_id: i64,
        session_uri: &str,
        session_size: u64,
        session_remote_id: &str,
    ) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET session_uri = ?1, session_size = ?2, session_remote_id = ?3 \
             WHERE id = ?4 AND lease_id = ?5 AND state = ?6",
            params![
                session_uri,
                session_size as i64,
                session_remote_id,
                job_id,
                lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn clear_session(&self, job_id: i64, lease_id: i64) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET session_uri = '', session_size = 0, session_remote_id = '' \
             WHERE id = ?1 AND lease_id = ?2 AND state = ?3",
            params![job_id, lease_id, STATE_UPLOADING],
        )?;
        Ok(changed > 0)
    }

    pub fn mark_success(&self, job: &Job, remote_file_id: &str) -> Result<bool> {
        let conn = self.write()?;
        let now = Utc::now().timestamp();
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, attempts = 0, next_attempt_at = 0, last_error = '', \
             pregenerated_id = '', session_uri = '', session_size = 0, session_remote_id = '', \
             remote_file_id = CASE WHEN ?2 = '' THEN remote_file_id ELSE ?2 END, updated_at = ?3 \
             WHERE id = ?4 AND fingerprint = ?5 AND lease_id = ?6 AND state = ?7",
            params![
                STATE_UPLOADED,
                remote_file_id,
                now,
                job.id,
                job.fingerprint,
                job.lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn mark_retry(&self, job: &Job, message: &str, next: DateTime<Utc>) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, next_attempt_at = ?2, last_error = ?3, updated_at = ?4 \
             WHERE id = ?5 AND fingerprint = ?6 AND lease_id = ?7 AND state = ?8",
            params![
                STATE_RETRY_WAIT,
                next.timestamp(),
                message,
                Utc::now().timestamp(),
                job.id,
                job.fingerprint,
                job.lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn mark_failed(&self, job: &Job, message: &str) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, last_error = ?2, pregenerated_id = '', \
             session_uri = '', session_size = 0, session_remote_id = '', updated_at = ?3 \
             WHERE id = ?4 AND fingerprint = ?5 AND lease_id = ?6 AND state = ?7",
            params![
                STATE_FAILED,
                message,
                Utc::now().timestamp(),
                job.id,
                job.fingerprint,
                job.lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn mark_canceled(&self, job: &Job, message: &str) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, last_error = ?2, pregenerated_id = '', \
             session_uri = '', session_size = 0, session_remote_id = '', updated_at = ?3 \
             WHERE id = ?4 AND fingerprint = ?5 AND lease_id = ?6 AND state = ?7",
            params![
                STATE_CANCELED,
                message,
                Utc::now().timestamp(),
                job.id,
                job.fingerprint,
                job.lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn mark_canceled_missing_source(&self, job: &Job, message: &str) -> Result<bool> {
        let conn = self.write()?;
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, last_error = ?2, pregenerated_id = '', \
             session_uri = '', session_size = 0, session_remote_id = '', source_missing = 1, \
             updated_at = ?3 \
             WHERE id = ?4 AND fingerprint = ?5 AND lease_id = ?6 AND state = ?7",
            params![
                STATE_CANCELED,
                message,
                Utc::now().timestamp(),
                job.id,
                job.fingerprint,
                job.lease_id,
                STATE_UPLOADING
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn retry_config(&self, config_id: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "UPDATE uploads SET state = ?1, attempts = 0, next_attempt_at = 0, last_error = '', \
             pregenerated_id = '', session_uri = '', session_size = 0, session_remote_id = '', \
             updated_at = ?2 \
             WHERE config_id = ?3 AND state IN (?4, ?5) AND source_missing = 0",
            params![
                STATE_QUEUED,
                Utc::now().timestamp(),
                config_id,
                STATE_RETRY_WAIT,
                STATE_FAILED
            ],
        )?;
        Ok(())
    }

    /// Re-queues one failed or retry-wait row for an immediate attempt and
    /// returns the row's configuration ID when it was eligible. Canceled rows
    /// are intentionally excluded: they represent missing sources or disabled
    /// configurations and are reconciled by rescans, not blind requeues.
    pub fn retry_job(&self, id: i64) -> Result<Option<String>> {
        let conn = self.write()?;
        let config_id = conn
            .query_row(
                "SELECT config_id FROM uploads \
                 WHERE id = ?1 AND state IN (?2, ?3) AND source_missing = 0",
                params![id, STATE_RETRY_WAIT, STATE_FAILED],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(config_id) = config_id else {
            return Ok(None);
        };
        let changed = conn.execute(
            "UPDATE uploads SET state = ?1, attempts = 0, next_attempt_at = 0, last_error = '', \
             pregenerated_id = '', session_uri = '', session_size = 0, session_remote_id = '', \
             updated_at = ?2 \
             WHERE id = ?3 AND state IN (?4, ?5) AND source_missing = 0",
            params![
                STATE_QUEUED,
                Utc::now().timestamp(),
                id,
                STATE_RETRY_WAIT,
                STATE_FAILED
            ],
        )?;
        Ok((changed > 0).then_some(config_id))
    }

    pub fn reset_destination(
        &self,
        config_id: &str,
        account_id: &str,
        remote_root: &str,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        let conn = self.write()?;
        conn.execute(
            "UPDATE uploads SET \
                remote_file_id = '', pregenerated_id = '', session_uri = '', session_size = 0, \
                session_remote_id = '', lease_id = lease_id + 1, account_id = ?1, remote_root = ?2, \
                state = CASE WHEN state IN ('uploaded', 'uploading') THEN 'queued' ELSE state END, \
                history_hidden = CASE WHEN state IN ('uploaded', 'uploading') THEN 0 ELSE history_hidden END, \
                attempts = CASE WHEN state IN ('uploaded', 'uploading') THEN 0 ELSE attempts END, \
                next_attempt_at = CASE WHEN state IN ('uploaded', 'uploading') THEN 0 ELSE next_attempt_at END, \
                last_error = CASE WHEN state IN ('uploaded', 'uploading') THEN '' ELSE last_error END, \
                updated_at = ?3 \
             WHERE config_id = ?4",
            params![account_id, remote_root, now, config_id],
        )?;
        Ok(())
    }

    pub fn bind_config_account(
        &self,
        config_id: &str,
        account_id: &str,
        remote_root: &str,
    ) -> Result<()> {
        let has_different = {
            let conn = self.write()?;
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM uploads \
                 WHERE config_id = ?1 AND account_id <> '' AND account_id <> ?2)",
                params![config_id, account_id],
                |row| row.get::<_, i64>(0),
            )? != 0
        };
        if has_different {
            return self.reset_destination(config_id, account_id, remote_root);
        }
        let conn = self.write()?;
        conn.execute(
            "UPDATE uploads SET account_id = ?1, remote_root = ?2 \
             WHERE config_id = ?3 AND (account_id <> ?1 OR remote_root <> ?2)",
            params![account_id, remote_root, config_id],
        )?;
        Ok(())
    }

    pub fn delete_config(&self, config_id: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "DELETE FROM uploads WHERE config_id = ?1",
            params![config_id],
        )?;
        conn.execute(
            "DELETE FROM remote_folders WHERE account_id = ?1",
            params![config_id],
        )?;
        conn.execute(
            "DELETE FROM baseline_files WHERE config_id = ?1",
            params![config_id],
        )?;
        Ok(())
    }

    pub fn job_ids_for_config(&self, config_id: &str) -> Result<Vec<i64>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached("SELECT id FROM uploads WHERE config_id = ?1")?;
        let rows = stmt.query_map(params![config_id], |row| row.get(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    pub fn all_job_ids(&self) -> Result<HashSet<i64>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached("SELECT id FROM uploads WHERE history_hidden = 0")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut ids = HashSet::new();
        for row in rows {
            ids.insert(row?);
        }
        Ok(ids)
    }

    /// Hides completed history (`uploaded`, `failed`, `canceled`) from
    /// Activity, Gallery, and queue stats while retaining fingerprint/dedup
    /// rows for incremental scans. Active queue states are never hidden.
    pub fn clear_completed_history(&self) -> Result<Vec<i64>> {
        let mut conn = self.write()?;
        let tx = conn.transaction()?;
        let ids = {
            let mut stmt = tx.prepare(
                "SELECT id FROM uploads WHERE history_hidden = 0 AND state IN (?1, ?2, ?3) ORDER BY id",
            )?;
            let rows = stmt.query_map(
                params![STATE_UPLOADED, STATE_FAILED, STATE_CANCELED],
                |row| row.get(0),
            )?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        tx.execute(
            "UPDATE uploads SET history_hidden = 1 WHERE history_hidden = 0 AND state IN (?1, ?2, ?3)",
            params![STATE_UPLOADED, STATE_FAILED, STATE_CANCELED],
        )?;
        tx.commit()?;
        Ok(ids)
    }

    pub fn replace_baseline(&self, config_id: &str, entries: &[(String, i64, i64)]) -> Result<()> {
        let mut conn = self.write()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM baseline_files WHERE config_id = ?1",
            params![config_id],
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO baseline_files(config_id, relative_path, size, modified_ms) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (relative_path, size, modified_ms) in entries {
                stmt.execute(params![config_id, relative_path, size, modified_ms])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_baseline(&self, config_id: &str) -> Result<HashMap<String, (i64, i64)>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached(
            "SELECT relative_path, size, modified_ms FROM baseline_files WHERE config_id = ?1",
        )?;
        let rows = stmt.query_map(params![config_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
            ))
        })?;
        let mut baseline = HashMap::new();
        for row in rows {
            let (relative_path, metadata) = row?;
            baseline.insert(relative_path, metadata);
        }
        Ok(baseline)
    }

    pub fn baseline_matches(
        &self,
        config_id: &str,
        relative_path: &str,
        size: i64,
        modified_ms: i64,
    ) -> Result<bool> {
        let conn = self.read()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM baseline_files \
             WHERE config_id = ?1 AND relative_path = ?2 AND size = ?3 AND modified_ms = ?4)",
            params![config_id, relative_path, size, modified_ms],
            |row| row.get::<_, i64>(0),
        )? != 0)
    }

    pub fn remove_baseline(&self, config_id: &str, relative_path: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "DELETE FROM baseline_files WHERE config_id = ?1 AND relative_path = ?2",
            params![config_id, relative_path],
        )?;
        Ok(())
    }

    pub fn clear_baseline(&self, config_id: &str) -> Result<()> {
        let conn = self.write()?;
        conn.execute(
            "DELETE FROM baseline_files WHERE config_id = ?1",
            params![config_id],
        )?;
        Ok(())
    }

    /// Returns recent per-file jobs ordered with active work first, then recent
    /// completions. Used by the UI to render per-file status and progress.
    pub fn recent_activity(&self, limit: usize) -> Result<Vec<UploadRecord>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached(RECENT_ACTIVITY_SQL)?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let error: String = row.get(5)?;
            let updated: i64 = row.get(6)?;
            Ok(UploadRecord {
                id: row.get(0)?,
                config_id: row.get(1)?,
                relative_path: row.get(2)?,
                state: row.get(3)?,
                attempts: row.get(4)?,
                last_error: if error.is_empty() { None } else { Some(error) },
                updated_at: DateTime::from_timestamp(updated, 0)
                    .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                bytes_total: row.get::<_, i64>(7)?.max(0) as u64,
                source_missing: row.get::<_, i64>(8)? != 0,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Returns tracked files for the gallery, ordered by persisted capture
    /// time (newest first) and then row ID. Rows whose media metadata has not
    /// been cached yet sort last.
    #[cfg(test)]
    pub fn gallery_records(&self, limit: usize) -> Result<Vec<GalleryRecord>> {
        Ok(self.gallery_records_page(0, limit)?.0)
    }

    /// Returns a capture-time-ordered page of gallery rows plus the total
    /// number of visible gallery rows. Ordering and pagination happen in SQL
    /// across the full dataset, so higher row IDs from bulk imports cannot push
    /// newer captures out of the result.
    pub fn gallery_records_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<GalleryRecord>, u64)> {
        let conn = self.read()?;
        let total: i64 = conn
            .prepare_cached(
                "SELECT COUNT(*) FROM uploads \
                 WHERE history_hidden = 0 AND source_missing = 0 \
                   AND NOT (substr(config_id, 1, 6) = 'steam-' \
                     AND (replace(relative_path, '\\', '/') LIKE 'thumbnails/%' \
                       OR replace(relative_path, '\\', '/') LIKE '%/thumbnails/%'))",
            )?
            .query_row([], |row| row.get(0))?;
        let total = u64::try_from(total).unwrap_or(0);
        let mut stmt = conn.prepare_cached(
            "SELECT id, config_id, relative_path, state, bytes_total, last_error, \
                    remote_file_id, remote_root, updated_at, \
                    width, height, image_created_at, file_modified_at, file_size \
             FROM uploads \
             WHERE history_hidden = 0 AND source_missing = 0 \
               AND NOT (substr(config_id, 1, 6) = 'steam-' \
                 AND (replace(relative_path, '\\', '/') LIKE 'thumbnails/%' \
                   OR replace(relative_path, '\\', '/') LIKE '%/thumbnails/%')) \
             ORDER BY image_created_at IS NULL, image_created_at DESC, id DESC \
             LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit as i64, offset as i64], |row| {
            let error: String = row.get(5)?;
            let updated: i64 = row.get(8)?;
            Ok(GalleryRecord {
                id: row.get(0)?,
                config_id: row.get(1)?,
                relative_path: row.get(2)?,
                state: row.get(3)?,
                bytes_total: row.get::<_, i64>(4)?.max(0) as u64,
                last_error: if error.is_empty() { None } else { Some(error) },
                remote_file_id: row.get(6)?,
                remote_root: row.get(7)?,
                updated_at: DateTime::from_timestamp(updated, 0)
                    .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                width: row
                    .get::<_, Option<i64>>(9)?
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| *value > 0),
                height: row
                    .get::<_, Option<i64>>(10)?
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| *value > 0),
                image_created_at: row
                    .get::<_, Option<i64>>(11)?
                    .and_then(DateTime::from_timestamp_millis),
                file_modified_at: row
                    .get::<_, Option<i64>>(12)?
                    .and_then(DateTime::from_timestamp_millis),
                file_size: row
                    .get::<_, Option<i64>>(13)?
                    .filter(|value| *value >= 0)
                    .map(|value| value as u64),
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok((records, total))
    }

    /// Returns visible gallery rows whose media metadata has not been cached
    /// yet. The service computes and persists metadata for these once.
    pub fn gallery_metadata_candidates(&self) -> Result<Vec<GalleryMetadataCandidate>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, local_path, fingerprint, created_at \
             FROM uploads \
             WHERE history_hidden = 0 AND source_missing = 0 AND image_created_at IS NULL \
               AND NOT (substr(config_id, 1, 6) = 'steam-' \
                 AND (replace(relative_path, '\\', '/') LIKE 'thumbnails/%' \
                   OR replace(relative_path, '\\', '/') LIKE '%/thumbnails/%')) \
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let created: i64 = row.get(3)?;
            Ok(GalleryMetadataCandidate {
                id: row.get(0)?,
                local_path: row.get(1)?,
                fingerprint: row.get(2)?,
                created_at: DateTime::from_timestamp(created, 0)
                    .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
            })
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        Ok(candidates)
    }

    /// Persists computed gallery metadata. Fingerprint guards prevent a stale
    /// compute from overwriting metadata reset by a changed file.
    pub fn update_gallery_metadata(&self, updates: &[GalleryMetadataUpdate]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut conn = self.write()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE uploads \
                 SET width = ?1, height = ?2, image_created_at = ?3, \
                     file_modified_at = ?4, file_size = ?5 \
                 WHERE id = ?6 AND fingerprint = ?7 AND history_hidden = 0",
            )?;
            for update in updates {
                stmt.execute(params![
                    update.width.map(i64::from),
                    update.height.map(i64::from),
                    update.image_created_at,
                    update.file_modified_at,
                    update.file_size,
                    update.id,
                    update.fingerprint,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upload_local_path(&self, id: i64) -> Result<Option<String>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached("SELECT local_path FROM uploads WHERE id = ?1")?;
        stmt.query_row(params![id], |row| row.get(0))
            .optional()
            .context("look up local path for upload")
    }

    pub fn gallery_target(&self, id: i64) -> Result<Option<(String, String)>> {
        let conn = self.read()?;
        let mut stmt =
            conn.prepare_cached("SELECT local_path, remote_file_id FROM uploads WHERE id = ?1")?;
        stmt.query_row(params![id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .context("look up gallery target")
    }

    /// Returns DB-wide state totals for Activity, independent of the most
    /// recent rows returned by `recent_activity`. Hidden history is excluded
    /// exactly as it is from activity queries and per-configuration stats.
    pub fn activity_counts(&self) -> Result<ActivityCounts> {
        let conn = self.read()?;
        let mut counts = ActivityCounts::default();
        let mut stmt = conn.prepare_cached(
            "SELECT state, COUNT(*) FROM uploads WHERE history_hidden = 0 GROUP BY state",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state, count) = row?;
            counts.total += count;
            match state.as_str() {
                STATE_QUEUED => counts.queued += count,
                STATE_UPLOADING => counts.uploading += count,
                STATE_UPLOADED => counts.uploaded += count,
                STATE_RETRY_WAIT => counts.retry_wait += count,
                STATE_FAILED => counts.failed += count,
                STATE_CANCELED => counts.canceled += count,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// Returns queue statistics for every configuration with visible rows in
    /// one grouped query so status polling does not issue per-config queries.
    pub fn stats_by_config(&self) -> Result<HashMap<String, QueueStats>> {
        let conn = self.read()?;
        let mut stmt = conn.prepare_cached(GROUPED_STATS_SQL)?;
        let rows = stmt.query_map([], |row| {
            let last_success: i64 = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                QueueStats {
                    queued: row.get(1)?,
                    uploading: row.get(2)?,
                    uploaded: row.get(3)?,
                    retry_wait: row.get(4)?,
                    failed: row.get(5)?,
                    canceled: row.get(6)?,
                    last_error: row.get(8)?,
                    last_success: (last_success > 0)
                        .then_some(last_success)
                        .and_then(|timestamp| DateTime::from_timestamp(timestamp, 0)),
                },
            ))
        })?;
        let mut stats = HashMap::new();
        for row in rows {
            let (config_id, entry) = row?;
            stats.insert(config_id, entry);
        }
        Ok(stats)
    }

    #[cfg(test)]
    pub fn stats(&self, config_id: &str) -> Result<QueueStats> {
        let conn = self.read()?;
        let mut stats = QueueStats::default();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT state, COUNT(*) FROM uploads WHERE config_id = ?1 AND history_hidden = 0 GROUP BY state",
            )?;
            let rows = stmt.query_map(params![config_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (state, count) = row?;
                match state.as_str() {
                    STATE_QUEUED => stats.queued = count,
                    STATE_UPLOADING => stats.uploading = count,
                    STATE_UPLOADED => stats.uploaded = count,
                    STATE_RETRY_WAIT => stats.retry_wait = count,
                    STATE_FAILED => stats.failed = count,
                    STATE_CANCELED => stats.canceled = count,
                    _ => {}
                }
            }
        }
        stats.last_error = conn
            .prepare_cached(
                "SELECT last_error FROM uploads WHERE config_id = ?1 AND history_hidden = 0 AND last_error <> '' \
                 ORDER BY updated_at DESC, id DESC LIMIT 1",
            )?
            .query_row(params![config_id], |row| row.get(0))
            .optional()?;
        let last_success: i64 = conn
            .prepare_cached(
                "SELECT COALESCE(MAX(updated_at), 0) FROM uploads WHERE config_id = ?1 AND state = ?2 AND history_hidden = 0",
            )?
            .query_row(params![config_id, STATE_UPLOADED], |row| row.get(0))?;
        if last_success > 0 {
            stats.last_success = DateTime::from_timestamp(last_success, 0);
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use tempfile::tempdir;

    fn store() -> UploadStore {
        let dir = tempdir().unwrap();
        UploadStore::open(dir.path().join("uploads.db")).unwrap()
    }

    #[test]
    fn enqueue_claim_and_upload_lifecycle() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-1",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-1",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        assert_eq!(s.stats("cfg").unwrap().queued, 1);

        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(job.fingerprint, "fp-1");
        assert_eq!(job.attempts, 1);
        assert!(s.claim_next(&["cfg".into()], Utc::now()).unwrap().is_none());

        s.mark_success(&job, "drive-file-1").unwrap();
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 1);
        assert_eq!(stats.queued, 0);

        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-1",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        assert_eq!(s.stats("cfg").unwrap().queued, 0);

        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-2",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let next = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(next.fingerprint, "fp-2");
        assert_eq!(next.remote_file_id, "drive-file-1");
    }

    #[test]
    fn only_active_configurations_are_claimed() {
        let s = store();
        s.enqueue(
            "other",
            "/tmp/b.png",
            "b.png",
            "fp",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        assert!(
            s.claim_next(&["active".into()], Utc::now())
                .unwrap()
                .is_none()
        );
        assert!(s.claim_next(&[], Utc::now()).unwrap().is_none());
    }

    #[test]
    fn changed_file_during_upload_remains_queued() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "old",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "new",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        assert!(!s.mark_success(&job, "remote-id").unwrap());
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        let next = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(next.fingerprint, "new");
        assert!(next.remote_file_id.is_empty());
    }

    #[test]
    fn destination_change_invalidates_inflight_lease() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "acct-old",
            "Old Folder",
        )
        .unwrap();
        let stale_job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.reset_destination("cfg", "acct-new", "New Folder")
            .unwrap();
        assert!(!s.mark_success(&stale_job, "drive-old").unwrap());
        assert!(!s.mark_retry(&stale_job, "late", Utc::now()).unwrap());
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);

        let fresh_job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_ne!(fresh_job.lease_id, stale_job.lease_id);
        assert!(fresh_job.remote_file_id.is_empty());
        assert!(s.mark_success(&fresh_job, "drive-new").unwrap());
        assert_eq!(s.stats("cfg").unwrap().uploaded, 1);
    }

    #[test]
    fn stale_lease_cannot_update_session_or_bytes() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let stale_job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.reset_destination("cfg", "account", "Screenshots")
            .unwrap();
        assert!(!s.set_bytes_total(&stale_job, 42).unwrap());
        assert!(
            !s.set_pregenerated_id(stale_job.id, stale_job.lease_id, "file")
                .unwrap()
        );
        assert!(
            !s.set_session(stale_job.id, stale_job.lease_id, "session", 42, "")
                .unwrap()
        );
        assert!(!s.clear_session(stale_job.id, stale_job.lease_id).unwrap());
    }

    #[test]
    fn activity_lists_active_work_before_completed_files() {
        let s = store();

        s.enqueue(
            "cfg",
            "/tmp/uploaded.jpg",
            "uploaded.jpg",
            "fp-uploaded",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&job, "remote-uploaded").unwrap();

        s.enqueue(
            "cfg",
            "/tmp/failed.jpg",
            "failed.jpg",
            "fp-failed",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_failed(&job, "boom").unwrap();

        s.enqueue(
            "cfg",
            "/tmp/retry.jpg",
            "retry.jpg",
            "fp-retry",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_retry(&job, "offline", Utc::now() + Duration::hours(1))
            .unwrap();

        s.enqueue(
            "cfg",
            "/tmp/uploading.jpg",
            "uploading.jpg",
            "fp-uploading",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();

        s.enqueue(
            "cfg",
            "/tmp/queued.jpg",
            "queued.jpg",
            "fp-queued",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();

        let activity = s.recent_activity(10).unwrap();
        let states: Vec<&str> = activity
            .iter()
            .map(|record| record.state.as_str())
            .collect();
        assert_eq!(
            states,
            vec!["uploading", "retry_wait", "failed", "queued", "uploaded"]
        );
        let failed = activity
            .iter()
            .find(|record| record.relative_path == "failed.jpg")
            .unwrap();
        assert_eq!(failed.last_error.as_deref(), Some("boom"));
        assert_eq!(failed.attempts, 1);

        let limited = s.recent_activity(2).unwrap();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].state, "uploading");
        assert_eq!(limited[1].state, "retry_wait");
    }

    #[test]
    fn retry_recovery_and_canceled_requeue() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_retry(&job, "offline", Utc::now() + Duration::hours(1))
            .unwrap();
        assert!(s.claim_next(&["cfg".into()], Utc::now()).unwrap().is_none());
        s.retry_config("cfg").unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(job.attempts, 1);
        s.recover_interrupted().unwrap();
        assert_eq!(s.stats("cfg").unwrap().queued, 1);

        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&job, "missing").unwrap();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.queued, 1);
        assert_eq!(stats.canceled, 0);
    }

    #[test]
    fn retry_job_and_config_requeue_only_eligible_rows() {
        let s = store();
        let enqueue = |name: &str, fp: &str| {
            s.enqueue(
                "cfg",
                &format!("/tmp/{name}"),
                name,
                fp,
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        };

        enqueue("failed.png", "fp-failed");
        let failed = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_failed(&failed, "boom").unwrap();

        enqueue("retry.png", "fp-retry");
        let retry = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert!(
            s.set_pregenerated_id(retry.id, retry.lease_id, "pregen")
                .unwrap()
        );
        assert!(
            s.set_session(retry.id, retry.lease_id, "session", 42, "session-remote")
                .unwrap()
        );
        s.mark_retry(&retry, "offline", Utc::now() + Duration::hours(1))
            .unwrap();

        enqueue("canceled.png", "fp-canceled");
        let canceled = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&canceled, "disabled").unwrap();

        enqueue("missing-failed.png", "fp-missing-failed");
        let missing_failed = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_failed(&missing_failed, "boom").unwrap();
        s.mark_sources_missing("cfg", &["missing-failed.png".into()])
            .unwrap();

        let activity = s.recent_activity(20).unwrap();
        let missing_record = activity
            .iter()
            .find(|record| record.relative_path == "missing-failed.png")
            .unwrap();
        assert!(missing_record.source_missing);

        // Canceled rows and rows with missing sources are not blindly requeued.
        assert!(s.retry_job(canceled.id).unwrap().is_none());
        assert!(s.retry_job(missing_failed.id).unwrap().is_none());
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.canceled, 1);
        assert_eq!(stats.failed, 2);
        assert_eq!(stats.queued, 0);

        // Per-file retry resets failure/retry metadata and session state, and
        // makes the job immediately claimable despite the old retry delay.
        assert_eq!(s.retry_job(failed.id).unwrap().as_deref(), Some("cfg"));
        assert_eq!(s.retry_job(retry.id).unwrap().as_deref(), Some("cfg"));
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.queued, 2);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.retry_wait, 0);
        assert_eq!(stats.canceled, 1);
        let claimed = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(claimed.id, failed.id);
        assert_eq!(claimed.attempts, 1);
        assert!(claimed.pregenerated_id.is_empty());
        assert!(claimed.session_uri.is_empty());
        s.mark_failed(&claimed, "again").unwrap();
        let claimed = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(claimed.id, retry.id);
        assert_eq!(claimed.attempts, 1);
        assert_eq!(claimed.session_size, 0);
        assert!(claimed.pregenerated_id.is_empty());
        assert!(claimed.session_uri.is_empty());
        assert!(claimed.session_remote_id.is_empty());
        s.mark_failed(&claimed, "again").unwrap();

        // Whole-config retry shares the same eligibility rules.
        s.retry_config("cfg").unwrap();
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.queued, 2);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.canceled, 1);
        assert_eq!(stats.retry_wait, 0);
        let activity = s.recent_activity(20).unwrap();
        let canceled_record = activity
            .iter()
            .find(|record| record.relative_path == "canceled.png")
            .unwrap();
        assert_eq!(canceled_record.state, "canceled");
        let missing_record = activity
            .iter()
            .find(|record| record.relative_path == "missing-failed.png")
            .unwrap();
        assert_eq!(missing_record.state, "failed");
    }

    #[test]
    fn activity_counts_cover_all_visible_rows_beyond_recent_limit() {
        let s = store();
        let enqueue = |name: &str| {
            s.enqueue(
                "cfg",
                &format!("/tmp/{name}"),
                name,
                &format!("fp-{name}"),
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        };

        for name in ["uploaded-a.png", "uploaded-b.png"] {
            enqueue(name);
            let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
            s.mark_success(&job, "remote").unwrap();
        }
        for name in ["failed-a.png", "failed-b.png"] {
            enqueue(name);
            let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
            s.mark_failed(&job, "boom").unwrap();
        }
        enqueue("canceled.png");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&job, "missing").unwrap();
        enqueue("retry.png");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_retry(&job, "offline", Utc::now() + Duration::hours(1))
            .unwrap();
        enqueue("uploading.png");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(job.relative_path, "uploading.png");
        enqueue("queued.png");

        assert_eq!(s.recent_activity(2).unwrap().len(), 2);
        let counts = s.activity_counts().unwrap();
        assert_eq!(counts.total, 8);
        assert_eq!(counts.uploaded, 2);
        assert_eq!(counts.failed, 2);
        assert_eq!(counts.canceled, 1);
        assert_eq!(counts.retry_wait, 1);
        assert_eq!(counts.queued, 1);
        assert_eq!(counts.uploading, 1);

        s.clear_completed_history().unwrap();
        let counts = s.activity_counts().unwrap();
        assert_eq!(counts.total, 3);
        assert_eq!(counts.uploaded, 0);
        assert_eq!(counts.failed, 0);
        assert_eq!(counts.canceled, 0);
        assert_eq!(counts.retry_wait, 1);
        assert_eq!(counts.queued, 1);
        assert_eq!(counts.uploading, 1);
    }

    #[test]
    fn destination_and_account_changes_requeue_without_stale_remote_ids() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "acct-old",
            "Old Folder",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&job, "drive-old").unwrap();
        assert_eq!(s.stats("cfg").unwrap().uploaded, 1);

        s.reset_destination("cfg", "acct-new", "New Folder")
            .unwrap();
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert!(job.remote_file_id.is_empty());
        s.mark_success(&job, "drive-new").unwrap();

        s.bind_config_account("cfg", "acct-new", "New Folder")
            .unwrap();
        assert_eq!(s.stats("cfg").unwrap().uploaded, 1);

        s.bind_config_account("cfg", "acct-third", "New Folder")
            .unwrap();
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert!(job.remote_file_id.is_empty());
    }

    #[test]
    fn clearing_history_removes_only_completed_jobs() {
        let s = store();
        let enqueue = |name: &str| {
            s.enqueue(
                "cfg",
                &format!("/tmp/{name}"),
                name,
                &format!("fp-{name}"),
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        };
        enqueue("uploaded.jpg");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&job, "remote-uploaded").unwrap();
        enqueue("failed.jpg");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_failed(&job, "boom").unwrap();
        enqueue("canceled.jpg");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&job, "missing").unwrap();
        enqueue("retry.jpg");
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_retry(&job, "offline", Utc::now() + Duration::hours(1))
            .unwrap();
        enqueue("uploading.jpg");
        let uploading = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        enqueue("queued.jpg");

        assert_eq!(s.job_ids_for_config("cfg").unwrap().len(), 6);
        assert_eq!(s.all_job_ids().unwrap().len(), 6);
        let removed = s.clear_completed_history().unwrap();
        assert_eq!(removed.len(), 3);
        let remaining_ids = s.all_job_ids().unwrap();
        assert_eq!(remaining_ids.len(), 3);
        assert!(remaining_ids.contains(&uploading.id));
        let stats = s.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.failed, 0);
        assert_eq!(stats.canceled, 0);
        assert_eq!(stats.queued, 1);
        assert_eq!(stats.uploading, 1);
        assert_eq!(stats.retry_wait, 1);
        assert!(s.clear_completed_history().unwrap().is_empty());
        assert_eq!(s.job_ids_for_config("cfg").unwrap().len(), 6);
        assert_eq!(s.gallery_records(10).unwrap().len(), 3);

        // Unchanged rescanning must not re-upload history-hidden files.
        s.enqueue(
            "cfg",
            "/tmp/uploaded.jpg",
            "uploaded.jpg",
            "fp-uploaded.jpg",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        assert_eq!(s.stats("cfg").unwrap().uploaded, 0);
        assert_eq!(s.stats("cfg").unwrap().queued, 1);
        assert_eq!(s.gallery_records(10).unwrap().len(), 3);

        // A changed file becomes visible again and is queued.
        s.enqueue(
            "cfg",
            "/tmp/uploaded.jpg",
            "uploaded.jpg",
            "fp-uploaded.jpg-v2",
            "md5-v2",
            "account",
            "Screenshots",
        )
        .unwrap();
        assert_eq!(s.stats("cfg").unwrap().queued, 2);
        let gallery = s.gallery_records(10).unwrap();
        assert_eq!(gallery.len(), 4);
        assert!(
            gallery.iter().any(|record| {
                record.relative_path == "uploaded.jpg" && record.state == "queued"
            })
        );
    }

    #[test]
    fn batched_scan_updates_record_metadata_and_reset_changed_gallery() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-a",
            "md5-a",
            "account",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&job, "remote-a").unwrap();
        s.update_gallery_metadata(&[GalleryMetadataUpdate {
            id: job.id,
            fingerprint: "fp-a".into(),
            width: Some(100),
            height: Some(50),
            image_created_at: 123,
            file_modified_at: Some(456),
            file_size: 789,
        }])
        .unwrap();

        s.enqueue(
            "cfg",
            "/tmp/b.png",
            "b.png",
            "fp-b",
            "md5-b",
            "account",
            "Screenshots",
        )
        .unwrap();
        let canceled = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&canceled, "missing").unwrap();

        s.apply_scan_updates(
            "cfg",
            "account",
            "Screenshots",
            &[
                ScanUpdate {
                    local_path: "/tmp/a.png".into(),
                    relative_path: "a.png".into(),
                    fingerprint: "fp-a-v2".into(),
                    md5: "md5-a-v2".into(),
                    fingerprint_size: Some(200),
                    fingerprint_modified_ns: Some(111),
                },
                ScanUpdate {
                    local_path: "/tmp/b.png".into(),
                    relative_path: "b.png".into(),
                    fingerprint: "fp-b".into(),
                    md5: "md5-b".into(),
                    fingerprint_size: Some(300),
                    fingerprint_modified_ns: Some(222),
                },
            ],
        )
        .unwrap();

        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        assert_eq!(snapshot.len(), 2);
        let a = &snapshot["a.png"];
        assert_eq!(a.fingerprint_size, Some(200));
        assert_eq!(a.fingerprint_modified_ns, Some(111));
        assert_eq!(a.state, "queued");
        let b = &snapshot["b.png"];
        assert_eq!(b.fingerprint_size, Some(300));
        assert_eq!(b.fingerprint_modified_ns, Some(222));
        assert_eq!(b.state, "queued");

        let gallery = s.gallery_records(10).unwrap();
        let a = gallery
            .iter()
            .find(|record| record.relative_path == "a.png")
            .unwrap();
        assert_eq!(a.width, None);
        assert_eq!(a.height, None);
        assert!(a.image_created_at.is_none());
        assert!(a.file_modified_at.is_none());
        assert!(a.file_size.is_none());
        assert_eq!(a.remote_file_id, "remote-a");
    }

    #[test]
    fn gallery_pages_order_by_capture_time_across_the_full_dataset() {
        let s = store();
        let mut ids = Vec::new();
        for index in 0..6 {
            let relative = format!("shot-{index}.png");
            s.enqueue(
                "cfg",
                &format!("/tmp/{relative}"),
                &relative,
                &format!("fp-{index}"),
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
            let id = s
                .gallery_records(100)
                .unwrap()
                .into_iter()
                .find(|record| record.relative_path == relative)
                .unwrap()
                .id;
            ids.push(id);
        }
        // Give the newest capture the oldest row ID, while later bulk rows
        // carry older capture timestamps.
        let capture_times = [600_i64, 500, 400, 300, 200, 100];
        let updates: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| GalleryMetadataUpdate {
                id: *id,
                fingerprint: format!("fp-{index}"),
                width: Some(640),
                height: Some(360),
                image_created_at: capture_times[index],
                file_modified_at: Some(capture_times[index]),
                file_size: 100,
            })
            .collect();
        s.update_gallery_metadata(&updates).unwrap();

        let (first_page, total) = s.gallery_records_page(0, 2).unwrap();
        assert_eq!(total, 6);
        assert_eq!(first_page.len(), 2);
        assert_eq!(first_page[0].relative_path, "shot-0.png");
        assert_eq!(first_page[1].relative_path, "shot-1.png");
        assert!(first_page[0].id < first_page[1].id);

        let (second_page, total) = s.gallery_records_page(2, 2).unwrap();
        assert_eq!(total, 6);
        assert_eq!(second_page.len(), 2);
        assert_eq!(second_page[0].relative_path, "shot-2.png");
        assert_eq!(second_page[1].relative_path, "shot-3.png");

        let (last_page, _) = s.gallery_records_page(4, 2).unwrap();
        assert_eq!(last_page.len(), 2);
        assert_eq!(last_page[0].relative_path, "shot-4.png");
        assert_eq!(last_page[1].relative_path, "shot-5.png");
        assert!(s.gallery_records_page(6, 2).unwrap().0.is_empty());

        // Ties fall back to row ID descending within the same capture instant.
        s.update_gallery_metadata(&[
            GalleryMetadataUpdate {
                id: ids[2],
                fingerprint: "fp-2".into(),
                width: Some(640),
                height: Some(360),
                image_created_at: capture_times[1],
                file_modified_at: Some(capture_times[1]),
                file_size: 100,
            },
            GalleryMetadataUpdate {
                id: ids[3],
                fingerprint: "fp-3".into(),
                width: Some(640),
                height: Some(360),
                image_created_at: capture_times[1],
                file_modified_at: Some(capture_times[1]),
                file_size: 100,
            },
        ])
        .unwrap();
        let (tie_page, _) = s.gallery_records_page(1, 3).unwrap();
        assert_eq!(tie_page[0].relative_path, "shot-3.png");
        assert_eq!(tie_page[1].relative_path, "shot-2.png");
        assert_eq!(tie_page[2].relative_path, "shot-1.png");
    }

    #[test]
    fn enqueue_with_fingerprint_records_scan_metadata() {
        let s = store();
        s.enqueue_with_fingerprint(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "account",
            "Screenshots",
            512,
            Some(123_456_789),
        )
        .unwrap();
        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        let entry = &snapshot["a.png"];
        assert_eq!(entry.fingerprint_size, Some(512));
        assert_eq!(entry.fingerprint_modified_ns, Some(123_456_789));
        assert!(entry.is_unchanged(512, Some(123_456_789)));
        assert!(!entry.is_unchanged(512, Some(123_456_790)));
        assert!(!entry.is_unchanged(513, Some(123_456_789)));
        assert!(!entry.is_unchanged(512, None));
    }

    #[test]
    fn binding_legacy_rows_preserves_remote_file_identity() {
        let s = store();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-old",
            "md5",
            "",
            "Screenshots",
        )
        .unwrap();
        let job = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&job, "drive-legacy").unwrap();
        s.bind_config_account("cfg", "acct-1", "Screenshots")
            .unwrap();
        assert_eq!(s.stats("cfg").unwrap().uploaded, 1);
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp-new",
            "md5",
            "acct-1",
            "Screenshots",
        )
        .unwrap();
        let next = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(next.remote_file_id, "drive-legacy");
    }

    #[test]
    fn scan_missing_reconciliation_updates_expected_states_and_hides_gallery() {
        let dir = tempdir().unwrap();
        let s = UploadStore::open(dir.path().join("uploads.db")).unwrap();
        let enqueue = |relative_path: &str, fingerprint: &str| {
            s.enqueue(
                "cfg",
                &format!("/tmp/{relative_path}"),
                relative_path,
                fingerprint,
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        };

        enqueue("uploaded.png", "fp-uploaded");
        let uploaded = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&uploaded, "remote-uploaded").unwrap();
        s.update_gallery_metadata(&[GalleryMetadataUpdate {
            id: uploaded.id,
            fingerprint: "fp-uploaded".into(),
            width: Some(10),
            height: Some(20),
            image_created_at: 1,
            file_modified_at: None,
            file_size: 100,
        }])
        .unwrap();

        enqueue("retry.png", "fp-retry");
        let retry = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert!(
            s.set_pregenerated_id(retry.id, retry.lease_id, "pregen")
                .unwrap()
        );
        assert!(
            s.set_session(retry.id, retry.lease_id, "session", 99, "session-remote")
                .unwrap()
        );
        s.mark_retry(&retry, "offline", Utc::now() + Duration::hours(1))
            .unwrap();

        enqueue("uploading.png", "fp-uploading");
        let uploading = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();

        enqueue("failed.png", "fp-failed");
        let failed = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_failed(&failed, "boom").unwrap();

        enqueue("canceled.png", "fp-canceled");
        let canceled = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&canceled, "manual").unwrap();

        enqueue("queued.png", "fp-queued");

        let missing: Vec<String> = [
            "uploaded.png",
            "retry.png",
            "uploading.png",
            "failed.png",
            "canceled.png",
            "queued.png",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(s.mark_sources_missing("cfg", &missing).unwrap(), 5);

        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        assert!(snapshot["uploaded.png"].source_missing);
        assert_eq!(snapshot["uploaded.png"].state, "uploaded");
        assert!(snapshot["queued.png"].source_missing);
        assert_eq!(snapshot["queued.png"].state, "canceled");
        assert!(snapshot["retry.png"].source_missing);
        assert_eq!(snapshot["retry.png"].state, "canceled");
        assert!(snapshot["failed.png"].source_missing);
        assert_eq!(snapshot["failed.png"].state, "failed");
        assert!(snapshot["canceled.png"].source_missing);
        assert_eq!(snapshot["canceled.png"].state, "canceled");
        assert!(!snapshot["uploading.png"].source_missing);
        assert_eq!(snapshot["uploading.png"].state, "uploading");

        let activity = s.recent_activity(20).unwrap();
        let error_for = |relative_path: &str| {
            activity
                .iter()
                .find(|record| record.relative_path == relative_path)
                .and_then(|record| record.last_error.clone())
        };
        assert_eq!(
            error_for("queued.png").as_deref(),
            Some(SOURCE_MISSING_MESSAGE)
        );
        assert_eq!(
            error_for("retry.png").as_deref(),
            Some(SOURCE_MISSING_MESSAGE)
        );
        assert_eq!(error_for("failed.png").as_deref(), Some("boom"));
        assert_eq!(error_for("canceled.png").as_deref(), Some("manual"));

        // The uploaded row retains its Drive identity even though the Gallery
        // hides it while the source is missing.
        assert_eq!(
            s.gallery_target(uploaded.id).unwrap().unwrap().1,
            "remote-uploaded"
        );
        let gallery = s.gallery_records(10).unwrap();
        assert_eq!(gallery.len(), 1);
        assert_eq!(gallery[0].relative_path, "uploading.png");

        // Retry session fields are cleared when a deleted pending job is canceled.
        let conn = rusqlite::Connection::open(dir.path().join("uploads.db")).unwrap();
        let session: (String, String, i64, String) = conn
            .query_row(
                "SELECT pregenerated_id, session_uri, session_size, session_remote_id \
                 FROM uploads WHERE relative_path = 'retry.png'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(session, (String::new(), String::new(), 0, String::new()));

        // The worker still owns the active upload and can complete it.
        assert!(s.mark_success(&uploading, "remote-uploading").unwrap());
        assert_eq!(s.stats("cfg").unwrap().uploaded, 2);
    }

    #[test]
    fn reappearing_source_clears_missing_and_remote_id_on_changed_content() {
        let s = store();
        let enqueue_with_meta = |relative_path: &str, fingerprint: &str, size: i64, mtime: i64| {
            s.enqueue_with_fingerprint(
                "cfg",
                &format!("/tmp/{relative_path}"),
                relative_path,
                fingerprint,
                "md5",
                "account",
                "Screenshots",
                size,
                Some(mtime),
            )
            .unwrap();
        };
        let missing = |relative_path: &str| vec![relative_path.to_owned()];

        enqueue_with_meta("uploaded.png", "fp-old", 100, 111);
        let uploaded = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_success(&uploaded, "remote-old").unwrap();
        assert_eq!(
            s.mark_sources_missing("cfg", &missing("uploaded.png"))
                .unwrap(),
            1
        );
        assert!(s.load_scan_snapshot("cfg").unwrap()["uploaded.png"].source_missing);

        // Same content returns: clear missing, keep uploaded state and Drive ID.
        enqueue_with_meta("uploaded.png", "fp-old", 100, 111);
        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        assert!(!snapshot["uploaded.png"].source_missing);
        assert_eq!(snapshot["uploaded.png"].state, "uploaded");
        assert_eq!(
            s.gallery_target(uploaded.id).unwrap().unwrap().1,
            "remote-old"
        );
        assert!(s.claim_next(&["cfg".into()], Utc::now()).unwrap().is_none());

        // The path disappears again, then a different file reuses it. The old
        // Drive file ID must be dropped so the new upload is not a PATCH.
        assert_eq!(
            s.mark_sources_missing("cfg", &missing("uploaded.png"))
                .unwrap(),
            1
        );
        enqueue_with_meta("uploaded.png", "fp-new", 200, 222);
        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        assert!(!snapshot["uploaded.png"].source_missing);
        assert_eq!(snapshot["uploaded.png"].state, "queued");
        assert!(s.gallery_target(uploaded.id).unwrap().unwrap().1.is_empty());
        let next = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        assert_eq!(next.fingerprint, "fp-new");
        assert!(next.remote_file_id.is_empty());
        s.mark_canceled(&next, "manual").unwrap();

        // A deleted queued row becomes canceled; when the same file returns it
        // is requeued even if size and mtime match.
        enqueue_with_meta("pending.png", "fp-pending", 50, 333);
        let pending = s.claim_next(&["cfg".into()], Utc::now()).unwrap().unwrap();
        s.mark_canceled(&pending, "manual").unwrap();
        assert_eq!(
            s.mark_sources_missing("cfg", &missing("pending.png"))
                .unwrap(),
            1
        );
        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        assert!(snapshot["pending.png"].source_missing);
        assert_eq!(snapshot["pending.png"].state, "canceled");
        enqueue_with_meta("pending.png", "fp-pending", 50, 333);
        let snapshot = s.load_scan_snapshot("cfg").unwrap();
        assert!(!snapshot["pending.png"].source_missing);
        assert_eq!(snapshot["pending.png"].state, "queued");
    }

    #[test]
    fn folder_cache_conditional_delete_preserves_newer_resolution() {
        let s = store();
        let key = "account:perm-1";
        s.folder_cache_put(key, "root", "Screenshots", "folder-old")
            .unwrap();
        assert!(
            !s.folder_cache_delete_if(key, "root", "Screenshots", "other")
                .unwrap()
        );
        assert_eq!(
            s.folder_cache_get(key, "root", "Screenshots")
                .unwrap()
                .as_deref(),
            Some("folder-old")
        );
        s.folder_cache_put(key, "root", "Screenshots", "folder-new")
            .unwrap();
        assert!(
            !s.folder_cache_delete_if(key, "root", "Screenshots", "folder-old")
                .unwrap()
        );
        assert_eq!(
            s.folder_cache_get(key, "root", "Screenshots")
                .unwrap()
                .as_deref(),
            Some("folder-new")
        );
        assert!(
            s.folder_cache_delete_if(key, "root", "Screenshots", "folder-new")
                .unwrap()
        );
        assert!(
            s.folder_cache_get(key, "root", "Screenshots")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn deleting_account_evicts_its_folder_cache() {
        let s = store();
        s.folder_cache_put("account:perm-1", "root", "Screenshots", "folder-1")
            .unwrap();
        s.folder_cache_put("account:perm-2", "root", "Screenshots", "folder-2")
            .unwrap();
        s.delete_account("perm-1").unwrap();
        assert!(
            s.folder_cache_get("account:perm-1", "root", "Screenshots")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            s.folder_cache_get("account:perm-2", "root", "Screenshots")
                .unwrap()
                .as_deref(),
            Some("folder-2")
        );
    }

    #[test]
    fn grouped_stats_match_per_config_stats() {
        let s = store();
        let enqueue = |config: &str, name: &str| {
            s.enqueue(
                config,
                &format!("/tmp/{config}-{name}"),
                &format!("{config}-{name}"),
                &format!("fp-{config}-{name}"),
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        };
        let enqueue_and_claim = |config: &str, name: &str| {
            enqueue(config, name);
            s.claim_next(&[config.to_owned()], Utc::now())
                .unwrap()
                .unwrap()
        };

        let retry = enqueue_and_claim("cfg-a", "retry.png");
        s.mark_retry(&retry, "offline", Utc::now() + Duration::hours(1))
            .unwrap();
        let failed_old = enqueue_and_claim("cfg-a", "failed-old.png");
        s.mark_failed(&failed_old, "old error").unwrap();
        let failed_new = enqueue_and_claim("cfg-a", "failed-new.png");
        s.mark_failed(&failed_new, "new error").unwrap();
        let missing = enqueue_and_claim("cfg-a", "missing.png");
        s.mark_failed(&missing, "missing error").unwrap();
        s.mark_sources_missing("cfg-a", &["cfg-a-missing.png".into()])
            .unwrap();
        let uploaded = enqueue_and_claim("cfg-a", "uploaded.png");
        s.mark_success(&uploaded, "remote-1").unwrap();
        let hidden = enqueue_and_claim("cfg-a", "hidden.png");
        s.mark_success(&hidden, "remote-hidden").unwrap();
        enqueue_and_claim("cfg-a", "uploading.png");
        enqueue("cfg-a", "queued.png");

        let canceled = enqueue_and_claim("cfg-b", "canceled.png");
        s.mark_canceled(&canceled, "manual").unwrap();
        enqueue("cfg-b", "queued.png");

        let hidden_only = enqueue_and_claim("cfg-c", "hidden-only.png");
        s.mark_success(&hidden_only, "remote-hidden-only").unwrap();

        {
            let conn = s.write().unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 100 WHERE relative_path = 'cfg-a-failed-old.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 300 WHERE relative_path = 'cfg-a-failed-new.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 150 WHERE relative_path = 'cfg-a-missing.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 120 WHERE relative_path = 'cfg-a-retry.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 20, last_error = 'stale error' \
                 WHERE relative_path = 'cfg-a-queued.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 200 WHERE relative_path = 'cfg-a-uploaded.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 999, history_hidden = 1 \
                 WHERE relative_path = 'cfg-a-hidden.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 500, history_hidden = 1 \
                 WHERE relative_path = 'cfg-c-hidden-only.png'",
                [],
            )
            .unwrap();
        }

        let grouped = s.stats_by_config().unwrap();
        for config in ["cfg-a", "cfg-b", "cfg-c", "cfg-empty"] {
            let expected = s.stats(config).unwrap();
            let actual = grouped.get(config).cloned().unwrap_or_default();
            assert_eq!(actual.queued, expected.queued, "{config} queued");
            assert_eq!(actual.uploading, expected.uploading, "{config} uploading");
            assert_eq!(actual.uploaded, expected.uploaded, "{config} uploaded");
            assert_eq!(
                actual.retry_wait, expected.retry_wait,
                "{config} retry_wait"
            );
            assert_eq!(actual.failed, expected.failed, "{config} failed");
            assert_eq!(actual.canceled, expected.canceled, "{config} canceled");
            assert_eq!(
                actual.last_error, expected.last_error,
                "{config} last_error"
            );
            assert_eq!(
                actual.last_success, expected.last_success,
                "{config} last_success"
            );
        }
        assert!(grouped.contains_key("cfg-a"));
        assert!(grouped.contains_key("cfg-b"));
        assert!(!grouped.contains_key("cfg-c"));
        assert!(!grouped.contains_key("cfg-empty"));
        let cfg_a = grouped.get("cfg-a").unwrap();
        assert_eq!(cfg_a.queued, 1);
        assert_eq!(cfg_a.uploading, 1);
        assert_eq!(cfg_a.uploaded, 1);
        assert_eq!(cfg_a.retry_wait, 1);
        assert_eq!(cfg_a.failed, 3);
        assert_eq!(cfg_a.canceled, 0);
        assert_eq!(cfg_a.last_error.as_deref(), Some("new error"));
        assert_eq!(
            cfg_a.last_success,
            Some(DateTime::from_timestamp(200, 0).unwrap())
        );
    }

    #[test]
    fn wal_read_pool_allows_reads_during_open_write_transaction() {
        let dir = tempdir().unwrap();
        let s = UploadStore::open(dir.path().join("uploads.db")).unwrap();
        s.enqueue(
            "cfg",
            "/tmp/a.png",
            "a.png",
            "fp",
            "md5",
            "account",
            "Screenshots",
        )
        .unwrap();
        {
            let read = s.read().unwrap();
            let mode: String = read
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal");
            let busy_timeout: i64 = read
                .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
                .unwrap();
            assert_eq!(busy_timeout, 5000);
            let query_only: i64 = read
                .query_row("PRAGMA query_only", [], |row| row.get(0))
                .unwrap();
            assert_eq!(query_only, 1);
        }

        let mut conn = s.write().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "UPDATE uploads SET state = 'uploaded', updated_at = 200 WHERE config_id = 'cfg'",
            [],
        )
        .unwrap();
        // A reader on its dedicated WAL connection sees the last committed
        // snapshot while the write transaction is still open.
        let during = s.stats("cfg").unwrap();
        assert_eq!(during.queued, 1);
        assert_eq!(during.uploaded, 0);
        tx.commit().unwrap();
        drop(conn);

        let after = s.stats("cfg").unwrap();
        assert_eq!(after.queued, 0);
        assert_eq!(after.uploaded, 1);
        assert_eq!(
            after.last_success,
            Some(DateTime::from_timestamp(200, 0).unwrap())
        );
    }

    #[test]
    fn recent_activity_orders_within_state_by_updated_at_then_id() {
        let s = store();
        for name in ["first.png", "second.png", "third.png"] {
            s.enqueue(
                "cfg",
                &format!("/tmp/{name}"),
                name,
                &format!("fp-{name}"),
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        }
        {
            let conn = s.write().unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 200 WHERE relative_path = 'first.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 100 WHERE relative_path = 'second.png'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE uploads SET updated_at = 200 WHERE relative_path = 'third.png'",
                [],
            )
            .unwrap();
        }
        let names: Vec<String> = s
            .recent_activity(10)
            .unwrap()
            .into_iter()
            .map(|record| record.relative_path)
            .collect();
        assert_eq!(names, vec!["third.png", "first.png", "second.png"]);
    }

    fn query_plan<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt
            .query_map(params, |row| row.get::<_, String>(3))
            .unwrap();
        rows.map(Result::unwrap).collect()
    }

    #[test]
    fn status_queries_use_activity_and_stats_indexes() {
        let s = store();
        let conn = s.read().unwrap();
        let activity_plan = query_plan(&conn, RECENT_ACTIVITY_SQL, params![100_i64]);
        assert!(
            activity_plan
                .iter()
                .any(|detail| detail.contains("idx_uploads_activity_order")),
            "activity query did not use ordering index: {activity_plan:?}"
        );
        assert!(
            !activity_plan
                .iter()
                .any(|detail| detail.contains("TEMP B-TREE")),
            "activity query still sorts: {activity_plan:?}"
        );

        let stats_plan = query_plan(&conn, GROUPED_STATS_SQL, []);
        assert!(
            stats_plan
                .iter()
                .any(|detail| detail.contains("idx_uploads_stats")),
            "grouped stats query did not use stats index: {stats_plan:?}"
        );
        assert!(
            stats_plan
                .iter()
                .any(|detail| detail.contains("idx_uploads_last_error")),
            "last-error lookup did not use partial index: {stats_plan:?}"
        );
    }
}
