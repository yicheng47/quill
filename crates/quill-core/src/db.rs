use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::{AppError, AppResult};

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/001_init.sql")),
    (2, include_str!("../migrations/002_vocab.sql")),
    (3, include_str!("../migrations/003_chats.sql")),
    (4, include_str!("../migrations/004_pdf_support.sql")),
    (5, include_str!("../migrations/005_collection_sort_order.sql")),
    (6, include_str!("../migrations/006_translations.sql")),
    (7, include_str!("../migrations/007_book_settings.sql")),
    (8, include_str!("../migrations/008_drop_book_settings.sql")),
    (9, include_str!("../migrations/009_normalize_timestamps.sql")),
    (10, include_str!("../migrations/010_replay_state.sql")),
    (11, include_str!("../migrations/011_lww_tiebreak_and_outbox.sql")),
    (12, include_str!("../migrations/012_vocab_context_explanation.sql")),
    (13, include_str!("../migrations/013_covers_in_db.sql")),
    (14, include_str!("../migrations/014_chats_pagination_index.sql")),
    (15, include_str!("../migrations/015_sync_local_history.sql")),
    (16, include_str!("../migrations/016_sync_publication.sql")),
    (17, include_str!("../migrations/017_sync_reconcile.sql")),
    (18, include_str!("../migrations/018_sync_recovery.sql")),
];

/// SQLite handle for the local library database.
///
/// Two connections: `conn` (write) and `read_conn` (read). SQLite WAL
/// mode allows concurrent readers alongside a single writer, and
/// `rusqlite::Connection` isn't `Sync` so each needs its own mutex.
/// Separating them keeps read queries independent from write locks.
///
/// Both connections live behind `Arc<Mutex<…>>` so `Db` is cheaply
/// `Clone`-able (for example, between the main command dispatcher and
/// background tasks like cover backfill).
type LocalSyncEditHook = Arc<dyn Fn() + Send + Sync>;

pub struct Db {
    /// Write connection — used by import, delete, and mutating commands.
    pub conn: Arc<Mutex<Connection>>,
    /// Read-only connection — used by query commands.
    pub read_conn: Arc<Mutex<Connection>>,
    /// Local app-data directory containing `quill.db`, `books/`, and `covers/`.
    pub data_dir: PathBuf,
    /// Optional post-commit hook fired strictly after `sync::capture::with_synced_tx`
    /// records a dirty revision, waking the background sync worker without
    /// holding any SQLite lock and without firing on remote projections.
    local_sync_edit_hook: Arc<Mutex<Option<LocalSyncEditHook>>>,
}

impl Clone for Db {
    fn clone(&self) -> Self {
        Self {
            conn: Arc::clone(&self.conn),
            read_conn: Arc::clone(&self.read_conn),
            data_dir: self.data_dir.clone(),
            local_sync_edit_hook: Arc::clone(&self.local_sync_edit_hook),
        }
    }
}

impl Db {
    /// Register or clear the post-commit local sync edit notifier.
    pub(crate) fn set_local_sync_edit_hook(&self, hook: Option<LocalSyncEditHook>) {
        if let Ok(mut guard) = self.local_sync_edit_hook.lock() {
            *guard = hook;
        }
    }

    /// Invoke the registered post-commit local sync edit hook (if any) outside
    /// any SQLite lock.
    pub(crate) fn notify_local_sync_edit(&self) {
        let hook = self
            .local_sync_edit_hook
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(cb) = hook {
            cb();
        }
    }
    /// Lock the read-only connection so query commands do not contend
    /// with write transactions.
    pub fn reader(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.read_conn.lock().expect("read_conn mutex")
    }

    /// Run a closure inside a `BEGIN IMMEDIATE` SQLite transaction on the write
    /// connection so the write lock is acquired before any reads (avoiding
    /// `SQLITE_BUSY_SNAPSHOT` upgrades under concurrent WAL connections).
    /// Commits on `Ok` and rolls back automatically if the closure returns
    /// an error or panics.
    pub fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> AppResult<T>,
    ) -> AppResult<T> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Open the DB with both the SQLite file and the blob directories
    /// (`books/`, `covers/`) under `app_data_dir`.
    pub fn init(app_data_dir: &Path) -> AppResult<Self> {
        let (db, _needs_backfill) = Self::init_with_backfill(app_data_dir)?;
        Ok(db)
    }

    /// Open the SQLite file read-only without running migrations. Used
    /// by the `quill-mcp` stdio subprocess — it's a second process
    /// reading the DB the desktop app owns; we must NOT attempt to write
    /// or migrate. WAL mode lets this reader coexist with the writer in
    /// the main app.
    pub fn open_readonly(db_path: &Path) -> AppResult<Self> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.execute_batch("PRAGMA busy_timeout=5000;")?;
        let data_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        let conn = Arc::new(Mutex::new(conn));
        Ok(Self {
            read_conn: conn.clone(),
            conn,
            data_dir,
            local_sync_edit_hook: Arc::new(Mutex::new(None)),
        })
    }

    /// Open the DB read-write without running migrations. Used by the
    /// `quill-mcp` subprocess when write tools are enabled. Like
    /// `open_readonly`, the desktop app owns schema evolution — this
    /// constructor opens the existing file with write permission.
    pub fn open_readwrite(db_path: &Path) -> AppResult<Self> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
        let data_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        let conn = Arc::new(Mutex::new(conn));
        Ok(Self {
            read_conn: conn.clone(),
            conn,
            data_dir,
            local_sync_edit_hook: Arc::new(Mutex::new(None)),
        })
    }

    /// Open the DB at `app_data_dir/quill.db` and ensure `books/` and
    /// `covers/` directories exist under `app_data_dir`.
    ///
    /// Returns `(db, needs_cover_backfill)`. The caller should run
    /// `backfill_cover_data` on a background thread when the flag is true.
    pub fn init_with_backfill(app_data_dir: &Path) -> AppResult<(Self, bool)> {
        fs::create_dir_all(app_data_dir)?;
        fs::create_dir_all(app_data_dir.join("books"))?;
        fs::create_dir_all(app_data_dir.join("covers"))?;

        let db_path = app_data_dir.join("quill.db");
        let conn = Connection::open(&db_path)?;

        // WAL mode lets concurrent readers (read_conn and the stdio MCP
        // subprocess) coexist with the single writer without blocking.
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=OFF;")?;

        Self::run_migrations(&conn)?;

        // One-time migration: convert absolute paths to relative
        Self::migrate_to_relative_paths(&conn, app_data_dir)?;

        let needs_cover_backfill: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM books WHERE cover_path IS NOT NULL AND cover_path != 'none' AND cover_data IS NULL)",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);

        let read_conn = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        read_conn.execute_batch("PRAGMA busy_timeout=5000;")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(read_conn)),
            data_dir: app_data_dir.to_path_buf(),
            local_sync_edit_hook: Arc::new(Mutex::new(None)),
        };

        // Ensure replica writer identity & backup-excluded local installation
        // token exist, rotating safely if restored from backup or mismatched.
        crate::sync::identity::ensure_or_rotate_identity(&db)?;

        Ok((db, needs_cover_backfill))
    }

    fn apply_migration(conn: &Connection, version: i64, sql: &str) -> AppResult<()> {
        if version >= 15 {
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            let res = (|| -> AppResult<()> {
                conn.execute_batch(sql)?;
                conn.execute("DELETE FROM schema_version", [])?;
                conn.execute(
                    "INSERT INTO schema_version (version) VALUES (?1)",
                    params![version],
                )?;
                Ok(())
            })();
            match res {
                Ok(()) => {
                    conn.execute_batch("COMMIT;")?;
                    return Ok(());
                }
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    log::error!("db: migration {version} failed: {e}");
                    return Err(e);
                }
            }
        }

        // ALTER TABLE migrations may fail if column already exists
        if version == 4 || version == 5 || version == 13 {
            let _ = conn.execute_batch(sql);
        } else if let Err(e) = conn.execute_batch(sql) {
            log::error!("db: migration {version} failed: {e}");
            return Err(e.into());
        }
        // Advance schema_version per migration, so a failure in a later
        // migration doesn't force successful earlier ones to re-run.
        conn.execute("DELETE FROM schema_version", [])?;
        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            params![version],
        )?;
        Ok(())
    }

    fn run_migrations(conn: &Connection) -> AppResult<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);",
        )?;

        let mut current: i64 = conn
            .query_row("SELECT COALESCE(MAX(version), 0) FROM schema_version", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);

        for &(version, sql) in MIGRATIONS {
            if version > current {
                log::info!("db: applying migration {version}");
                Self::apply_migration(conn, version, sql)?;
                current = version;
            }
        }

        Ok(())
    }

    /// Current schema version, read from the migration runner state. Returns
    /// `0` if the version row hasn't been seeded yet (fresh DB before any
    /// migrations ran) or the read fails. Used by the startup banner so a
    /// triaged log file leads with the actual on-disk version.
    pub fn schema_version(&self) -> i64 {
        let conn = match self.read_conn.lock() {
            Ok(c) => c,
            Err(_) => return 0,
        };
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    /// Resolve a relative path (e.g. "books/abc.epub") to an absolute path using data_dir.
    /// If the path is already absolute, returns it as-is.
    pub fn resolve_path(&self, relative: &str) -> PathBuf {
        let path = Path::new(relative);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.data_dir.join(relative)
        }
    }

    /// Run migrations on an already-open connection.
    pub fn run_migrations_on(conn: &Connection) -> AppResult<()> {
        Self::run_migrations(conn)
    }

    /// Run migrations up to (and including) `max_version`. For tests that need
    /// to seed data at a specific schema version before applying a later migration.
    #[cfg(test)]
    pub fn run_migrations_up_to(conn: &Connection, max_version: i64) -> AppResult<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);",
        )?;

        let mut current: i64 = conn
            .query_row("SELECT COALESCE(MAX(version), 0) FROM schema_version", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);

        for &(version, sql) in MIGRATIONS {
            if version > max_version {
                break;
            }
            if version > current {
                Self::apply_migration(conn, version, sql)?;
                current = version;
            }
        }

        Ok(())
    }

    /// One-time backfill: read existing cover files from disk into the
    /// `cover_data` BLOB column. Three-phase to avoid holding the DB
    /// lock during file I/O:
    /// 1. Quick read-conn query to find candidates
    /// 2. Read files from disk (no lock held)
    /// 3. Brief write-conn lock to store each cover
    pub fn backfill_cover_data(&self) {
        let data_dir = self.data_dir.clone();

        // Phase 1: find candidates via read conn
        let rows: Vec<(String, String)> = {
            let Ok(conn) = self.read_conn.lock() else { return };
            let Ok(mut stmt) = conn.prepare(
                "SELECT id, cover_path FROM books
                 WHERE cover_data IS NULL
                   AND cover_path IS NOT NULL
                   AND cover_path != 'none'",
            ) else { return };
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .into_iter()
                .flatten()
                .flatten()
                .collect()
        };

        if rows.is_empty() {
            return;
        }

        log::info!("db: backfilling cover_data for {} books", rows.len());

        // Phase 2: read files (no lock held)
        let loaded: Vec<(String, Vec<u8>)> = rows
            .into_iter()
            .filter_map(|(id, cover_path)| {
                let abs = if Path::new(&cover_path).is_absolute() {
                    PathBuf::from(&cover_path)
                } else {
                    data_dir.join(&cover_path)
                };
                match fs::read(&abs) {
                    Ok(bytes) => Some((id, bytes)),
                    Err(e) => {
                        log::warn!("db: backfill cover_data failed for {id}: {e}");
                        None
                    }
                }
            })
            .collect();

        // Phase 3: brief write lock per cover
        for (id, bytes) in &loaded {
            if let Ok(conn) = self.conn.lock() {
                let _ = conn.execute(
                    "UPDATE books SET cover_data = ?1 WHERE id = ?2",
                    params![bytes, id],
                );
            }
        }

        log::info!("db: backfilled {} cover(s)", loaded.len());
    }

    /// Migrate existing absolute paths in the books table to relative paths.
    fn migrate_to_relative_paths(conn: &Connection, data_dir: &Path) -> AppResult<()> {
        let prefix = format!(
            "{}/",
            data_dir.to_string_lossy().trim_end_matches('/')
        );

        let mut stmt = conn.prepare(
            "SELECT id, file_path, cover_path FROM books WHERE file_path LIKE '/%'",
        )?;
        let rows: Vec<(String, String, Option<String>)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;

        for (id, file_path, cover_path) in rows {
            let rel_file = match file_path.strip_prefix(&prefix) {
                Some(rel) => rel.to_string(),
                None => file_path,
            };
            let rel_cover = cover_path.map(|c| match c.strip_prefix(&prefix) {
                Some(rel) => rel.to_string(),
                None => c,
            });

            conn.execute(
                "UPDATE books SET file_path = ?1, cover_path = ?2 WHERE id = ?3",
                params![rel_file, rel_cover, id],
            )?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn init_creates_db_and_blob_dirs_in_app_data_dir() {
        let dir = TempDir::new().unwrap();
        let (db, needs_backfill) = Db::init_with_backfill(dir.path()).unwrap();

        assert!(!needs_backfill);
        assert!(dir.path().join("quill.db").exists());
        assert!(dir.path().join("books").exists());
        assert!(dir.path().join("covers").exists());

        let resolved = db.resolve_path("books/foo.epub");
        assert_eq!(resolved, dir.path().join("books/foo.epub"));
    }

    #[test]
    fn with_tx_commits_and_rolls_back_on_error() {
        let (_dir, db) = setup();
        db.with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('k1', 'v1')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let err: AppResult<()> = db.with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('k2', 'v2')",
                [],
            )?;
            Err(AppError::Other("abort".into()))
        });
        assert!(err.is_err());

        let conn = db.reader();
        let v1: String = conn
            .query_row("SELECT value FROM settings WHERE key = 'k1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v1, "v1");
        let k2_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM settings WHERE key = 'k2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(k2_count, 0);
    }

    #[test]
    fn with_tx_immediate_prevents_busy_snapshot_across_connections() {
        let (dir, db1) = setup();
        let db2 = Db::open_readwrite(&dir.path().join("quill.db")).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        db1.with_tx(|tx| {
            tx.execute(
                "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
                 VALUES ('b1', 'Book', 'Author', 'books/b1.epub', 'epub', 'unread', 0, ?1, ?1)",
                params![now],
            )?;
            Ok(())
        })
        .unwrap();

        let (read_done_tx, read_done_rx) = std::sync::mpsc::channel();
        let writer2 = std::thread::spawn(move || {
            read_done_rx.recv().unwrap();
            db2.with_tx(|tx| {
                tx.execute(
                    "INSERT INTO settings (key, value) VALUES ('concurrent_writer', 'ok')",
                    [],
                )?;
                Ok(())
            })
        });

        let deleted_path: String = db1
            .with_tx(|tx| {
                let path: String = tx.query_row(
                    "SELECT file_path FROM books WHERE id = 'b1'",
                    [],
                    |r| r.get(0),
                )?;
                read_done_tx.send(()).unwrap();
                // Hold the transaction across the read-to-write transition so a
                // DEFERRED transaction would allow writer2 to commit first and
                // fail the subsequent DELETE with SQLITE_BUSY_SNAPSHOT.
                std::thread::sleep(std::time::Duration::from_millis(60));
                tx.execute("DELETE FROM books WHERE id = 'b1'", [])?;
                Ok(path)
            })
            .expect("IMMEDIATE write transaction must not fail with SQLITE_BUSY_SNAPSHOT");

        writer2
            .join()
            .unwrap()
            .expect("second independent connection should complete after first commits");

        assert_eq!(deleted_path, "books/b1.epub");
        let conn = db1.reader();
        let books_left: i64 = conn
            .query_row("SELECT COUNT(*) FROM books WHERE id = 'b1'", [], |r| r.get(0))
            .unwrap();
        let concurrent_val: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'concurrent_writer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(books_left, 0);
        assert_eq!(concurrent_val, "ok");
    }

    fn setup() -> (TempDir, Db) {
        let dir = TempDir::new().unwrap();
        let db = Db::init(dir.path()).unwrap();
        (dir, db)
    }

    #[test]
    fn test_fresh_db_creates_schema_version() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let version: i64 =
            conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 18);
    }

    #[test]
    fn test_fresh_db_creates_all_tables() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(tables.contains(&"books".to_string()));
        assert!(tables.contains(&"settings".to_string()));
        assert!(tables.contains(&"highlights".to_string()));
        assert!(tables.contains(&"vocab_words".to_string()));
        assert!(tables.contains(&"chats".to_string()));
        assert!(tables.contains(&"chat_messages".to_string()));
        assert!(tables.contains(&"translations".to_string()));
        assert!(tables.contains(&"book_settings".to_string()));
        assert!(tables.contains(&"schema_version".to_string()));
        assert!(tables.contains(&"_replay_state".to_string()));
        assert!(tables.contains(&"_tombstones".to_string()));
        assert!(tables.contains(&"_pending_publish".to_string()));
        assert!(tables.contains(&"sync_local_state".to_string()));
        assert!(tables.contains(&"sync_books".to_string()));
        assert!(tables.contains(&"sync_reading_states".to_string()));
        assert!(tables.contains(&"sync_highlights".to_string()));
        assert!(tables.contains(&"sync_bookmarks".to_string()));
        assert!(tables.contains(&"sync_vocab_words".to_string()));
        assert!(tables.contains(&"sync_collections".to_string()));
        assert!(tables.contains(&"sync_collection_memberships".to_string()));
        assert!(tables.contains(&"sync_chats".to_string()));
        assert!(tables.contains(&"sync_chat_messages".to_string()));
        assert!(tables.contains(&"sync_dirty_revisions".to_string()));
        assert!(tables.contains(&"sync_destinations".to_string()));
        assert!(tables.contains(&"sync_destination_writers".to_string()));
        assert!(tables.contains(&"sync_writer_manifest_receipts".to_string()));
        assert!(tables.contains(&"sync_known_remote_blobs".to_string()));
        assert!(tables.contains(&"sync_staged_generations".to_string()));
        assert!(tables.contains(&"sync_staged_objects".to_string()));
        assert!(tables.contains(&"sync_staged_revisions".to_string()));
        assert!(tables.contains(&"sync_writer_receive_state".to_string()));
        assert!(tables.contains(&"sync_download_queue".to_string()));
        assert!(tables.contains(&"sync_reconcile_state".to_string()));
        assert!(tables.contains(&"sync_recovery_runs".to_string()));
        assert!(tables.contains(&"sync_migration_baselines".to_string()));
    }

    #[test]
    fn test_idempotent_migrations() {
        let (_dir, db) = setup();
        // Running init again should not fail
        let conn = db.conn.lock().unwrap();
        Db::run_migrations_on(&conn).unwrap();
        let version: i64 =
            conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 18);
    }

    #[test]
    fn test_books_has_format_column() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis();
        // Insert without format — should default to 'epub'
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'Test', 'Author', 'books/test.epub', 'reading', 0, ?1, ?1)",
            params![now_ms],
        )
        .unwrap();
        let format: String =
            conn.query_row("SELECT format FROM books WHERE id = 'b1'", [], |r| r.get(0)).unwrap();
        assert_eq!(format, "epub");
    }

    #[test]
    fn test_schema_version_count() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        // Should have exactly one row
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_chats_pagination_index_order() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let columns = conn
            .prepare(
                "SELECT name, \"desc\" FROM pragma_index_xinfo('idx_chats_pinned_updated')
                 WHERE key = 1 ORDER BY seqno",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert_eq!(
            columns,
            [("pinned".to_string(), true), ("updated_at".to_string(), true), ("id".to_string(), false)]
        );
    }

    // -----------------------------------------------------------------------
    // Migration 009 integrity — TEXT → INTEGER millis conversion.
    //
    // These tests seed a v8 DB with realistic RFC-3339 strings matching every
    // precision chrono's to_rfc3339() emits (bare, .SSS, nanosecond, `Z` vs
    // `+00:00` suffix), run migration 9 via the framework, and verify each
    // row's INTEGER value equals `DateTime::parse_from_rfc3339(orig).timestamp_millis()`.
    // -----------------------------------------------------------------------

    fn rfc3339_to_millis(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap_or_else(|_| panic!("test bug: malformed RFC-3339: {s}"))
            .timestamp_millis()
    }

    fn seed_v8(dir: &TempDir) -> Connection {
        let conn = Connection::open(dir.path().join("quill.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;").unwrap();
        Db::run_migrations_up_to(&conn, 8).unwrap();
        conn
    }

    #[test]
    fn test_migration_009_converts_book_timestamps() {
        let dir = TempDir::new().unwrap();
        let conn = seed_v8(&dir);

        // Cover every format chrono to_rfc3339() can emit.
        let ts_bare      = "2024-01-15T12:34:56+00:00";           // no sub-second
        let ts_millis    = "2024-06-15T12:34:56.789+00:00";       // 3 digits
        let ts_nanos     = "2026-03-10T08:15:30.123456789+00:00"; // 9 digits
        let ts_z         = "2025-12-25T00:00:00Z";                // Z suffix, no frac
        let ts_z_millis  = "2025-12-25T00:00:00.500Z";            // Z suffix with millis

        for (id, c, u) in [
            ("b1", ts_bare, ts_millis),
            ("b2", ts_nanos, ts_z),
            ("b3", ts_z_millis, ts_bare),
        ] {
            conn.execute(
                "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
                 VALUES (?1, 'T', 'A', 'books/x.epub', 'reading', 0, ?2, ?3)",
                params![id, c, u],
            ).unwrap();
        }

        Db::run_migrations_up_to(&conn, 9).unwrap();

        // Verify column types are INTEGER.
        let (ty_c, ty_u): (String, String) = {
            let mut types = std::collections::HashMap::new();
            let mut stmt = conn.prepare("PRAGMA table_info(books)").unwrap();
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?))).unwrap();
            for row in rows {
                let (n, t) = row.unwrap();
                types.insert(n, t);
            }
            (types.remove("created_at").unwrap(), types.remove("updated_at").unwrap())
        };
        assert_eq!(ty_c, "INTEGER");
        assert_eq!(ty_u, "INTEGER");

        // Verify values.
        for (id, expected_c, expected_u) in [
            ("b1", rfc3339_to_millis(ts_bare), rfc3339_to_millis(ts_millis)),
            ("b2", rfc3339_to_millis(ts_nanos), rfc3339_to_millis(ts_z)),
            ("b3", rfc3339_to_millis(ts_z_millis), rfc3339_to_millis(ts_bare)),
        ] {
            let (c, u): (i64, i64) = conn.query_row(
                "SELECT created_at, updated_at FROM books WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!(c, expected_c, "book {id} created_at mismatch");
            assert_eq!(u, expected_u, "book {id} updated_at mismatch");
        }
    }

    #[test]
    fn test_migration_009_adds_updated_at_to_append_only_tables() {
        let dir = TempDir::new().unwrap();
        let conn = seed_v8(&dir);

        // Parent book.
        let book_ts = "2024-01-15T12:34:56+00:00";
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'T', 'A', 'books/x.epub', 'reading', 0, ?1, ?1)",
            params![book_ts],
        ).unwrap();

        // Bookmark, highlight (both had only created_at pre-migration).
        let bm_ts = "2024-02-20T08:00:00+00:00";
        conn.execute(
            "INSERT INTO bookmarks (id, book_id, cfi, created_at)
             VALUES ('bm1', 'b1', 'epubcfi(/6/4!)', ?1)",
            params![bm_ts],
        ).unwrap();
        let hl_ts = "2024-03-01T10:30:45.500+00:00";
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, created_at)
             VALUES ('hl1', 'b1', 'epubcfi(/6/4!/2)', 'yellow', ?1)",
            params![hl_ts],
        ).unwrap();

        // Translation + chat_message (also created_at-only).
        let tr_ts = "2024-04-10T14:15:00+00:00";
        conn.execute(
            "INSERT INTO translations (id, book_id, source_text, translated_text, target_language, created_at)
             VALUES ('tr1', 'b1', 'hello', '你好', 'zh', ?1)",
            params![tr_ts],
        ).unwrap();

        let chat_ts = "2024-05-15T09:00:00+00:00";
        conn.execute(
            "INSERT INTO chats (id, book_id, title, pinned, created_at, updated_at)
             VALUES ('c1', 'b1', 'Chat', 0, ?1, ?1)",
            params![chat_ts],
        ).unwrap();
        let msg_ts = "2024-05-15T09:00:05+00:00";
        conn.execute(
            "INSERT INTO chat_messages (id, chat_id, role, content, created_at)
             VALUES ('m1', 'c1', 'user', 'hi', ?1)",
            params![msg_ts],
        ).unwrap();

        Db::run_migrations_up_to(&conn, 9).unwrap();

        // For append-only tables, updated_at should equal created_at.
        for (sql, expected) in [
            ("SELECT created_at, updated_at FROM bookmarks WHERE id = 'bm1'", rfc3339_to_millis(bm_ts)),
            ("SELECT created_at, updated_at FROM highlights WHERE id = 'hl1'", rfc3339_to_millis(hl_ts)),
            ("SELECT created_at, updated_at FROM translations WHERE id = 'tr1'", rfc3339_to_millis(tr_ts)),
            ("SELECT created_at, updated_at FROM chat_messages WHERE id = 'm1'", rfc3339_to_millis(msg_ts)),
        ] {
            let (c, u): (i64, i64) = conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert_eq!(c, expected, "{sql}: created_at mismatch");
            assert_eq!(u, expected, "{sql}: updated_at should equal created_at for append-only tables");
        }
    }

    #[test]
    fn test_migration_009_collection_books_backfilled_with_migration_time() {
        let dir = TempDir::new().unwrap();
        let conn = seed_v8(&dir);

        let book_ts = "2024-01-15T12:34:56+00:00";
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'T', 'A', 'books/x.epub', 'reading', 0, ?1, ?1)",
            params![book_ts],
        ).unwrap();
        let coll_ts = "2024-02-01T00:00:00+00:00";
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at) VALUES ('c1', 'Favorites', 0, ?1)",
            params![coll_ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO collection_books (collection_id, book_id) VALUES ('c1', 'b1')",
            [],
        ).unwrap();

        let before_migrate_ms = chrono::Utc::now().timestamp_millis();
        Db::run_migrations_up_to(&conn, 9).unwrap();
        let after_migrate_ms = chrono::Utc::now().timestamp_millis();

        let (c, u): (i64, i64) = conn.query_row(
            "SELECT created_at, updated_at FROM collection_books WHERE collection_id = 'c1' AND book_id = 'b1'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        // Backfilled with migration time — within the bracket [before, after].
        assert!(c >= before_migrate_ms - 1000 && c <= after_migrate_ms + 1000, "created_at {c} not in bracket");
        assert!(u >= before_migrate_ms - 1000 && u <= after_migrate_ms + 1000, "updated_at {u} not in bracket");
    }

    #[test]
    fn test_migration_009_vocab_next_review_nullable_preserved() {
        let dir = TempDir::new().unwrap();
        let conn = seed_v8(&dir);

        let book_ts = "2024-01-15T12:34:56+00:00";
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'T', 'A', 'books/x.epub', 'reading', 0, ?1, ?1)",
            params![book_ts],
        ).unwrap();

        // One vocab with next_review_at set, one without.
        let nr_ts = "2024-07-01T00:00:00+00:00";
        conn.execute(
            "INSERT INTO vocab_words (id, book_id, word, definition, mastery, review_count, next_review_at, created_at, updated_at)
             VALUES ('v1', 'b1', 'hello', 'greeting', 'new', 0, ?1, ?2, ?2)",
            params![nr_ts, book_ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO vocab_words (id, book_id, word, definition, mastery, review_count, next_review_at, created_at, updated_at)
             VALUES ('v2', 'b1', 'world', 'planet', 'new', 0, NULL, ?1, ?1)",
            params![book_ts],
        ).unwrap();

        Db::run_migrations_up_to(&conn, 9).unwrap();

        let nr1: Option<i64> = conn.query_row(
            "SELECT next_review_at FROM vocab_words WHERE id = 'v1'", [], |r| r.get(0),
        ).unwrap();
        let nr2: Option<i64> = conn.query_row(
            "SELECT next_review_at FROM vocab_words WHERE id = 'v2'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(nr1, Some(rfc3339_to_millis(nr_ts)));
        assert_eq!(nr2, None);
    }

    #[test]
    fn test_migration_009_preserves_row_counts_and_fk_integrity() {
        let dir = TempDir::new().unwrap();
        let conn = seed_v8(&dir);

        // Seed every table with some rows.
        let ts = "2024-06-15T12:00:00+00:00";
        for i in 0..5 {
            conn.execute(
                "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
                 VALUES (?1, 'T', 'A', 'books/x.epub', 'reading', 0, ?2, ?2)",
                params![format!("b{i}"), ts],
            ).unwrap();
        }
        for i in 0..3 {
            conn.execute(
                "INSERT INTO bookmarks (id, book_id, cfi, created_at) VALUES (?1, 'b0', 'cfi', ?2)",
                params![format!("bm{i}"), ts],
            ).unwrap();
        }
        for i in 0..4 {
            conn.execute(
                "INSERT INTO highlights (id, book_id, cfi_range, color, created_at) VALUES (?1, 'b1', 'cfi', 'yellow', ?2)",
                params![format!("hl{i}"), ts],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at) VALUES ('c1', 'Top', 0, ?1)",
            params![ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO collection_books (collection_id, book_id) VALUES ('c1', 'b0'), ('c1', 'b1')",
            [],
        ).unwrap();

        let counts_before: Vec<(String, i64)> = [
            "books", "bookmarks", "highlights", "collections", "collection_books",
            "vocab_words", "chats", "chat_messages", "translations",
        ]
        .iter()
        .map(|t| {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                .unwrap();
            (t.to_string(), n)
        })
        .collect();

        Db::run_migrations_up_to(&conn, 9).unwrap();

        // Row counts unchanged.
        for (t, expected) in counts_before {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, expected, "{t} row count changed");
        }

        // FK integrity post-migration.
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        let violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(violations, 0, "foreign key violations after migration");
    }

    // -----------------------------------------------------------------------
    // Migration 011 integrity — `updated_by_device` backfill + `_pending_publish`
    // creation. Seeds a v10 DB with rows on every LWW-backed table, runs 011,
    // verifies the new column defaults to 'migration' on every legacy row and
    // the outbox is empty.
    // -----------------------------------------------------------------------

    #[test]
    fn test_migration_011_backfills_updated_by_device_and_creates_outbox() {
        let dir = TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("quill.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;").unwrap();
        Db::run_migrations_up_to(&conn, 10).unwrap();

        let ts = chrono::Utc::now().timestamp_millis();

        // Seed one row on every LWW-backed table (parents first).
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'T', 'A', 'books/x.epub', 'reading', 0, ?1, ?1)",
            params![ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at) VALUES ('c1', 'Top', 0, ?1, ?1)",
            params![ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at) VALUES ('c1', 'b1', ?1, ?1)",
            params![ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, created_at, updated_at)
             VALUES ('h1', 'b1', 'epubcfi(/6/4!/2)', 'yellow', ?1, ?1)",
            params![ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO vocab_words (id, book_id, word, definition, mastery, review_count, created_at, updated_at)
             VALUES ('v1', 'b1', 'serendipity', 'fortunate accident', 'new', 0, ?1, ?1)",
            params![ts],
        ).unwrap();
        conn.execute(
            "INSERT INTO chats (id, book_id, title, pinned, created_at, updated_at)
             VALUES ('ch1', 'b1', 'New chat', 0, ?1, ?1)",
            params![ts],
        ).unwrap();

        // Apply migration 011.
        Db::run_migrations_up_to(&conn, 11).unwrap();

        // Every legacy row got the sentinel.
        for (sql, expected) in [
            ("SELECT updated_by_device FROM books WHERE id = 'b1'", "migration"),
            ("SELECT updated_by_device FROM collections WHERE id = 'c1'", "migration"),
            ("SELECT updated_by_device FROM collection_books WHERE collection_id = 'c1' AND book_id = 'b1'", "migration"),
            ("SELECT updated_by_device FROM highlights WHERE id = 'h1'", "migration"),
            ("SELECT updated_by_device FROM vocab_words WHERE id = 'v1'", "migration"),
            ("SELECT updated_by_device FROM chats WHERE id = 'ch1'", "migration"),
        ] {
            let got: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
            assert_eq!(got, expected, "{sql}");
        }

        // Column declared NOT NULL — INSERT without it should fail.
        let err = conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, created_at, updated_at, updated_by_device)
             VALUES ('h2', 'b1', 'epubcfi(/6/4!/4)', 'pink', ?1, ?1, NULL)",
            params![ts],
        );
        assert!(err.is_err(), "NULL into NOT NULL column should fail");

        // _pending_publish exists and is empty.
        let outbox_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM _pending_publish", [], |r| r.get(0)).unwrap();
        assert_eq!(outbox_count, 0);

        // schema_version advanced.
        let v: i64 = conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 11);
    }

    #[test]
    fn test_migration_009_malformed_timestamp_rolls_back() {
        let dir = TempDir::new().unwrap();
        let conn = seed_v8(&dir);

        let ts = "2024-06-15T12:00:00+00:00";
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'T', 'A', 'books/x.epub', 'reading', 0, ?1, ?1)",
            params![ts],
        ).unwrap();
        // Inject a malformed timestamp — julianday returns NULL, the NOT NULL
        // INSERT fails, the whole migration rolls back.
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b2', 'Bad', 'A', 'books/y.epub', 'reading', 0, 'not a date', ?1)",
            params![ts],
        ).unwrap();

        let result = Db::run_migrations_up_to(&conn, 9);
        assert!(result.is_err(), "migration should fail on malformed timestamp");

        // Schema is unchanged: created_at is still TEXT, both rows still present.
        let ty: String = conn.query_row(
            "SELECT type FROM pragma_table_info('books') WHERE name = 'created_at'",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(ty, "TEXT", "books.created_at should still be TEXT after rollback");

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2, "rows should still be present after rollback");

        // schema_version should still be 8.
        let v: i64 = conn
            .query_row("SELECT version FROM schema_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 8, "schema_version should not advance on failed migration");
    }
}
