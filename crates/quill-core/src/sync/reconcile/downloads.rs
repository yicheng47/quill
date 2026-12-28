//! Independent binary download verification, safe `.sync-downloads/` staging,
//! atomic book installation into `books/`, cover installation into
//! `books.cover_data`, durable retry/cancellation, and crash-boundary recovery
//! (#370 M3c).

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use uuid::Uuid;

use crate::db::Db;
use crate::error::AppError;
use crate::sync::format::{check_blob_payload_allowed, FormatError, ObjectKey, Sha256Digest};
use crate::sync::merge::{BookRecord, ReplicaProjection};
use crate::sync::publish::{
    check_not_aborted, verify_active_binding_on, verify_blob_file_streaming, BindingToken,
    DestinationKey, DurablePublishError, ProviderError, PublicationRuntimeMode,
    SyncObjectProvider,
};

use super::project::{
    allocate_distinct_book_rel_path, canonical_rel_path_key, is_safe_book_rel_path,
    verify_cover_bytes, AffectedIds, LocalAssetInspection,
};
use super::receive::record_verified_downloaded_blob_in_tx;
use super::{ensure_reconcile_schema_ready_on, ReconcileError, ReconcileResult};

const STAGING_DOWNLOADS_REL_DIR: &str = ".sync-downloads";
const INITIAL_RETRY_BACKOFF_MS: i64 = 5_000;
const MAX_RETRY_BACKOFF_MS: i64 = 300_000;
const PLACEHOLDER_RECHECK_BACKOFF_MS: [i64; 5] = [500, 1_000, 2_000, 4_000, 8_000];
const MAX_PLACEHOLDER_PENDING_ATTEMPTS: u64 = PLACEHOLDER_RECHECK_BACKOFF_MS.len() as u64;
const MAX_CONCURRENCY_DEFER_ATTEMPTS: u64 = 10;
const CONCURRENCY_DEFER_REASON: &str = "placeholder_pending: DeferredConcurrencyLimit";

/// Kind of binary asset managed independently in `sync_download_queue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AssetKind {
    BookFile,
    Cover,
}

impl AssetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BookFile => "book_file",
            Self::Cover => "cover",
        }
    }

    pub fn parse(raw: &str) -> ReconcileResult<Self> {
        match raw {
            "book_file" => Ok(Self::BookFile),
            "cover" => Ok(Self::Cover),
            other => Err(ReconcileError::CorruptState(format!(
                "invalid download asset_kind: {other}"
            ))),
        }
    }
}

/// Durable per-asset download status stored in `sync_download_queue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    Pending,
    InProgress,
    Failed,
    Cancelled,
}

impl DownloadStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> ReconcileResult<Self> {
        match raw {
            "pending" => Ok(Self::Pending),
            "in_progress" => Ok(Self::InProgress),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(ReconcileError::CorruptState(format!(
                "invalid download status: {other}"
            ))),
        }
    }
}

/// Public snapshot of one durable `sync_download_queue` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadQueueEntry {
    pub book_id: String,
    pub asset_kind: AssetKind,
    pub digest: Sha256Digest,
    pub byte_length: u64,
    pub media_type: String,
    pub object_key: ObjectKey,
    pub status: DownloadStatus,
    pub attempt_count: u64,
    pub next_retry_at: Option<i64>,
    pub staged_rel_path: Option<String>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Deterministic interruption points used by offline tests to simulate crashes
/// or concurrent mid-download / mid-receive mutations at every boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallBoundary {
    /// After `receive_remote_updates` snapshots local state and verifies remote
    /// peer metadata, immediately before `BEGIN IMMEDIATE` metadata commit.
    DuringMetadataReadBeforeCommit,
    /// After metadata merge, visible projection, receipts, and queue commit,
    /// before starting binary downloads.
    AfterMetadataMergeBeforeDownloads,
    /// After claiming a queue entry (`status = 'in_progress'`), before provider fetch.
    AfterClaimBeforeFetch,
    /// After writing raw downloaded bytes to `.sync-downloads/dl-*.tmp`, before
    /// length/SHA-256/header verification.
    AfterFetchBeforeVerify,
    /// After independent verification succeeded on `.sync-downloads/dl-*.tmp`,
    /// before atomic rename into `books/` or `UPDATE books SET cover_data`.
    AfterVerifyBeforeInstall,
    /// For `BookFile` only: after atomic rename into `books/`, before deleting
    /// the queue row and committing SQLite.
    AfterFileRenameBeforeDbCommit,
}

/// Optional test hook invoked at every install boundary. Returning `Err(reason)`
/// deterministically interrupts execution with `ReconcileError::InterruptedAtBoundary`.
pub type InstallBoundaryHook<'a> =
    dyn FnMut(InstallBoundary, Option<(&str, AssetKind)>) -> Result<(), String> + 'a;

/// Summary of one download queue processing pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadPassSummary {
    pub installed_books: usize,
    pub installed_covers: usize,
    pub failed: usize,
    pub pending_placeholders: usize,
    pub earliest_placeholder_recheck_at: Option<i64>,
    pub skipped_backoff: usize,
    pub skipped_cancelled: usize,
    pub skipped_stale: usize,
    pub recovered_from_interruption: usize,
    pub affected: AffectedIds,
}

impl DownloadPassSummary {
    pub(crate) fn merge_from(&mut self, other: &Self) {
        self.installed_books += other.installed_books;
        self.installed_covers += other.installed_covers;
        self.failed += other.failed;
        self.pending_placeholders += other.pending_placeholders;
        self.earliest_placeholder_recheck_at = match (
            self.earliest_placeholder_recheck_at,
            other.earliest_placeholder_recheck_at,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.skipped_backoff += other.skipped_backoff;
        self.skipped_cancelled += other.skipped_cancelled;
        self.skipped_stale += other.skipped_stale;
        self.recovered_from_interruption += other.recovered_from_interruption;
        self.affected.merge_from(&other.affected);
    }
}

pub(crate) fn validate_download_staged_rel_path(rel: &str) -> ReconcileResult<()> {
    let Some(name) = rel.strip_prefix(".sync-downloads/") else {
        return Err(ReconcileError::CorruptState(format!(
            "invalid download staged path: {rel:?}"
        )));
    };
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || Path::new(rel).is_absolute()
        || !(name.starts_with("dl-") && name.ends_with(".tmp"))
    {
        return Err(ReconcileError::CorruptState(format!(
            "invalid download staged filename: {rel:?}"
        )));
    }
    Ok(())
}

fn remove_owned_staged_download(data_dir: &Path, rel: Option<&str>) {
    if let Some(rel) = rel {
        if validate_download_staged_rel_path(rel).is_ok() {
            let _ = fs::remove_file(data_dir.join(rel));
        }
    }
}

pub(crate) fn remove_owned_staged_downloads(data_dir: &Path, rels: &[String]) {
    for rel in rels {
        remove_owned_staged_download(data_dir, Some(rel.as_str()));
    }
}

fn compute_retry_backoff_ms(attempt_count: u64) -> i64 {
    let shift = attempt_count.saturating_sub(1).min(8) as u32;
    INITIAL_RETRY_BACKOFF_MS
        .saturating_mul(1i64 << shift)
        .min(MAX_RETRY_BACKOFF_MS)
}

/// Atomically install `staged_path` into `target_path`, keeping any existing
/// readable copy at `target_path` intact on failure.
fn atomic_replace_file(staged_path: &Path, target_path: &Path) -> std::io::Result<()> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        fs::rename(staged_path, target_path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        let mut src: Vec<u16> = staged_path.as_os_str().encode_wide().collect();
        src.push(0);
        let mut dst: Vec<u16> = target_path.as_os_str().encode_wide().collect();
        dst.push(0);
        let ok = unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedStagedStamp {
    byte_length: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn capture_regular_file_stamp(path: &Path) -> std::io::Result<VerifiedStagedStamp> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "staged download path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(VerifiedStagedStamp {
            byte_length: meta.len(),
            modified: meta.modified().ok(),
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Ok(VerifiedStagedStamp {
            byte_length: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

fn sync_staged_file_to_disk(path: &Path) -> std::io::Result<()> {
    // Open with write access (without truncating) because Windows
    // `FlushFileBuffers` requires write access on the handle.
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    file.sync_all()
}

/// Validate that a queued `object_key` is strictly the canonical blob key
/// `ObjectKey::blob(dest.library_id, digest)` for the active destination.
fn validate_queue_blob_key(
    dest: &DestinationKey,
    digest: &Sha256Digest,
    object_key: &ObjectKey,
) -> ReconcileResult<()> {
    if object_key.library_id() != &dest.library_id {
        return Err(ReconcileError::Format(FormatError::CrossLibraryObject {
            expected: dest.library_id.as_str().to_string(),
            actual: object_key.library_id().as_str().to_string(),
            object_key: object_key.as_str(),
        }));
    }
    let expected = ObjectKey::blob(dest.library_id.clone(), digest.clone());
    if object_key != &expected {
        return Err(ReconcileError::CorruptState(format!(
            "queued download key {} does not match canonical blob key {}",
            object_key, expected
        )));
    }
    Ok(())
}

pub(crate) fn load_download_queue_on(
    conn: &rusqlite::Connection,
    dest: &DestinationKey,
) -> ReconcileResult<Vec<DownloadQueueEntry>> {
    let mut stmt = conn.prepare(
        "SELECT book_id, asset_kind, digest, byte_length, media_type, object_key,
                status, attempt_count, next_retry_at, staged_rel_path, last_error,
                created_at, updated_at
         FROM sync_download_queue
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
         ORDER BY
           CASE asset_kind WHEN 'cover' THEN 0 ELSE 1 END ASC,
           book_id ASC",
    )?;
    let rows = stmt
        .query_map(
            params![dest.provider, dest.account_id, dest.library_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, i64>(12)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (
        book_id,
        kind_raw,
        digest_raw,
        len_i64,
        media_type,
        key_raw,
        status_raw,
        attempts_i64,
        next_retry_at,
        staged_rel_path,
        last_error,
        created_at,
        updated_at,
    ) in rows
    {
        let digest = Sha256Digest::parse_canonical(&digest_raw)?;
        let object_key = ObjectKey::parse(&key_raw)?;
        validate_queue_blob_key(dest, &digest, &object_key)?;
        out.push(DownloadQueueEntry {
            book_id,
            asset_kind: AssetKind::parse(&kind_raw)?,
            digest,
            byte_length: u64::try_from(len_i64)
                .map_err(|_| ReconcileError::CorruptState("negative queue byte_length".into()))?,
            media_type,
            object_key,
            status: DownloadStatus::parse(&status_raw)?,
            attempt_count: u64::try_from(attempts_i64)
                .map_err(|_| ReconcileError::CorruptState("negative queue attempt_count".into()))?,
            next_retry_at,
            staged_rel_path,
            last_error,
            created_at,
            updated_at,
        });
    }
    Ok(out)
}

/// Synchronize `sync_download_queue` inside an active `BEGIN IMMEDIATE`
/// transaction so every missing/damaged live asset is queued, stale/deleted or
/// already-valid entries are removed, and explicit durable `'cancelled'`
/// entries are preserved unless `retry_cancelled` is true.
///
/// Returns `(newly_enqueued, retired_staged_rel_paths)` so the caller can
/// unlink any retired `.sync-downloads/dl-*.tmp` files after commit.
pub(crate) fn sync_download_queue_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    projection: &ReplicaProjection,
    local_assets: &LocalAssetInspection,
    retry_cancelled: bool,
    now: i64,
) -> ReconcileResult<(usize, Vec<String>)> {
    let existing = load_download_queue_on(tx, dest)?;
    let mut existing_map: std::collections::BTreeMap<(String, AssetKind), DownloadQueueEntry> =
        std::collections::BTreeMap::new();
    for entry in existing {
        existing_map.insert((entry.book_id.clone(), entry.asset_kind), entry);
    }

    let mut retired_staged_paths = Vec::new();

    // 1. Delete queue entries for books no longer alive, assets already valid
    //    locally, or books without covers.
    let mut keys_to_delete: BTreeSet<(String, AssetKind)> = BTreeSet::new();
    for (book_id, kind) in existing_map.keys() {
        if !projection.books.contains_key(book_id)
            || local_assets.valid_assets.contains(&(book_id.clone(), *kind))
            || (*kind == AssetKind::Cover && local_assets.books_without_cover.contains(book_id))
        {
            keys_to_delete.insert((book_id.clone(), *kind));
        }
    }
    for (book_id, kind) in &keys_to_delete {
        tx.execute(
            "DELETE FROM sync_download_queue
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND book_id = ?4 AND asset_kind = ?5",
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                book_id,
                kind.as_str(),
            ],
        )?;
        if let Some(removed) = existing_map.remove(&(book_id.clone(), *kind)) {
            if let Some(rel) = removed.staged_rel_path {
                retired_staged_paths.push(rel);
            }
        }
    }

    // 2. Enqueue missing or damaged live assets.
    let mut newly_enqueued = 0usize;
    for spec in &local_assets.missing_assets {
        if !projection.books.contains_key(&spec.book_id) {
            continue;
        }
        let key = (spec.book_id.clone(), spec.asset_kind);
        match existing_map.get(&key) {
            None => {
                tx.execute(
                    "INSERT INTO sync_download_queue
                       (provider, account_id, library_id, book_id, asset_kind, digest,
                        byte_length, media_type, object_key, status, attempt_count,
                        next_retry_at, staged_rel_path, last_error, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', 0, NULL, NULL, NULL, ?10, ?10)",
                    params![
                        dest.provider,
                        dest.account_id,
                        dest.library_id.as_str(),
                        spec.book_id,
                        spec.asset_kind.as_str(),
                        spec.digest.as_prefixed_str(),
                        spec.byte_length as i64,
                        spec.media_type,
                        spec.object_key.as_str(),
                        now,
                    ],
                )?;
                newly_enqueued += 1;
            }
            Some(prev) => {
                let ref_changed = prev.digest != spec.digest
                    || prev.byte_length != spec.byte_length
                    || prev.object_key != spec.object_key
                    || prev.media_type != spec.media_type;
                if ref_changed {
                    if let Some(ref old_rel) = prev.staged_rel_path {
                        retired_staged_paths.push(old_rel.clone());
                    }
                    tx.execute(
                        "UPDATE sync_download_queue
                         SET digest = ?1, byte_length = ?2, media_type = ?3, object_key = ?4,
                             status = 'pending', attempt_count = 0, next_retry_at = NULL,
                             staged_rel_path = NULL, last_error = NULL, updated_at = ?5
                         WHERE provider = ?6 AND account_id = ?7 AND library_id = ?8
                           AND book_id = ?9 AND asset_kind = ?10",
                        params![
                            spec.digest.as_prefixed_str(),
                            spec.byte_length as i64,
                            spec.media_type,
                            spec.object_key.as_str(),
                            now,
                            dest.provider,
                            dest.account_id,
                            dest.library_id.as_str(),
                            spec.book_id,
                            spec.asset_kind.as_str(),
                        ],
                    )?;
                    newly_enqueued += 1;
                } else if prev.status == DownloadStatus::Cancelled && retry_cancelled {
                    tx.execute(
                        "UPDATE sync_download_queue
                         SET status = 'pending', next_retry_at = NULL, last_error = NULL, updated_at = ?1
                         WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
                           AND book_id = ?5 AND asset_kind = ?6",
                        params![
                            now,
                            dest.provider,
                            dest.account_id,
                            dest.library_id.as_str(),
                            spec.book_id,
                            spec.asset_kind.as_str(),
                        ],
                    )?;
                    newly_enqueued += 1;
                }
            }
        }
    }

    Ok((newly_enqueued, retired_staged_paths))
}

/// Recover any `in_progress` download queue rows left behind by a prior crash
/// or interruption without damaging readable copies or re-downloading already
/// installed verified files.
pub(crate) fn recover_interrupted_downloads(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    now: i64,
) -> ReconcileResult<(usize, AffectedIds)> {
    let entries = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let all = load_download_queue_on(&tx, &token.destination)?;
        tx.commit()?;
        all
    };

    let mut recovered = 0usize;
    let mut affected = AffectedIds::default();

    for entry in entries {
        if entry.status != DownloadStatus::InProgress {
            continue;
        }
        recovered += 1;

        // Inspect existing target and staged temp file OUTSIDE any write lock.
        let target_info: Option<(String, Option<Vec<u8>>, bool, String)> = {
            let conn = db.reader();
            conn.query_row(
                "SELECT b.file_path, b.cover_data, sb.is_deleted, sb.record_json
                 FROM books b
                 INNER JOIN sync_books sb ON sb.id = b.id
                 WHERE b.id = ?1",
                params![entry.book_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<Vec<u8>>>(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
        };

        let mut already_installed = false;
        let mut stale = false;

        match target_info {
            None => stale = true,
            Some((file_path, cover_data, is_deleted, record_json)) => {
                if is_deleted {
                    stale = true;
                } else if let Ok(rec) = serde_json::from_str::<BookRecord>(&record_json) {
                    let expected_ref = match entry.asset_kind {
                        AssetKind::BookFile => Some(&rec.file_ref),
                        AssetKind::Cover => rec.cover_ref.as_ref(),
                    };
                    match expected_ref {
                        Some(cref)
                            if cref.digest == entry.digest.as_prefixed_str()
                                && cref.byte_length == entry.byte_length =>
                        {
                            match entry.asset_kind {
                                AssetKind::BookFile => {
                                    if is_safe_book_rel_path(&file_path) {
                                        let canon = canonical_rel_path_key(&file_path);
                                        let shared_with_other = {
                                            let conn = db.reader();
                                            let mut stmt = conn.prepare(
                                                "SELECT file_path FROM books WHERE id != ?1",
                                            )?;
                                            let others = stmt
                                                .query_map(params![entry.book_id], |r| {
                                                    r.get::<_, String>(0)
                                                })?
                                                .collect::<Result<Vec<_>, _>>()?;
                                            others
                                                .iter()
                                                .any(|p| canonical_rel_path_key(p) == canon)
                                        };
                                        let abs = db.resolve_path(&file_path);
                                        if !shared_with_other
                                            && abs.exists()
                                            && !fs::symlink_metadata(&abs)
                                                .ok()
                                                .is_some_and(|m| m.file_type().is_symlink())
                                            && verify_blob_file_streaming(
                                                &entry.object_key,
                                                &abs,
                                                &entry.digest,
                                                entry.byte_length,
                                            )
                                            .is_ok()
                                        {
                                            already_installed = true;
                                        }
                                    }
                                }
                                AssetKind::Cover => {
                                    if let Some(ref bytes) = cover_data {
                                        if verify_cover_bytes(&entry.object_key, bytes, cref) {
                                            already_installed = true;
                                        }
                                    }
                                }
                            }
                        }
                        _ => stale = true,
                    }
                } else {
                    stale = true;
                }
            }
        }

        if stale || already_installed {
            let mut conn = db
                .conn
                .lock()
                .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_reconcile_schema_ready_on(&tx)?;
            let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
            tx.execute(
                "DELETE FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5 AND status = 'in_progress'",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
            )?;
            if already_installed {
                record_verified_downloaded_blob_in_tx(
                    &tx,
                    &token.destination,
                    &entry.digest,
                    entry.byte_length,
                    &entry.object_key,
                    now,
                )?;
                affected.book_ids.insert(entry.book_id.clone());
                match entry.asset_kind {
                    AssetKind::BookFile => {
                        affected.book_file_ids.insert(entry.book_id.clone());
                    }
                    AssetKind::Cover => {
                        affected.cover_book_ids.insert(entry.book_id.clone());
                    }
                }
            }
            tx.commit()?;
            drop(conn);
            remove_owned_staged_download(&db.data_dir, entry.staged_rel_path.as_deref());
            continue;
        }

        // Check whether a staged temp file from a crash after verification is
        // still intact; otherwise remove partial/corrupt temp file and reset
        // queue row to `pending`.
        let staged_valid = entry.staged_rel_path.as_deref().is_some_and(|rel| {
            validate_download_staged_rel_path(rel).is_ok() && {
                let abs = db.data_dir.join(rel);
                abs.exists()
                    && verify_blob_file_streaming(
                        &entry.object_key,
                        &abs,
                        &entry.digest,
                        entry.byte_length,
                    )
                    .is_ok()
            }
        });

        let keep_staged = if staged_valid {
            entry.staged_rel_path.clone()
        } else {
            remove_owned_staged_download(&db.data_dir, entry.staged_rel_path.as_deref());
            None
        };

        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        tx.execute(
            "UPDATE sync_download_queue
             SET status = 'pending', staged_rel_path = ?1, updated_at = ?2
             WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5
               AND book_id = ?6 AND asset_kind = ?7 AND status = 'in_progress'",
            params![
                keep_staged,
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                entry.book_id,
                entry.asset_kind.as_str(),
            ],
        )?;
        tx.commit()?;
    }

    Ok((recovered, affected))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SingleDownloadResult {
    InstalledBook,
    InstalledCover,
    WaitingPlaceholder { next_retry_at: i64 },
    Failed,
    SkippedBackoff,
    SkippedCancelled,
    SkippedStale,
}

fn is_acknowledged_placeholder_wait(err: &ProviderError) -> Option<&str> {
    let ProviderError::Transient { reason, .. } = err else {
        return None;
    };
    let trimmed = reason.trim();
    if matches!(
        trimmed,
        "placeholder_pending: download requested"
            | "placeholder_pending: Requested"
            | "placeholder_pending: AlreadyInFlight"
            | "placeholder_pending: DeferredConcurrencyLimit"
    ) {
        Some(trimmed)
    } else {
        None
    }
}

fn compute_placeholder_recheck_backoff_ms(attempt_count: u64) -> i64 {
    let idx = attempt_count
        .saturating_sub(1)
        .min((PLACEHOLDER_RECHECK_BACKOFF_MS.len() - 1) as u64) as usize;
    PLACEHOLDER_RECHECK_BACKOFF_MS[idx]
}

/// Process all runnable entries in `sync_download_queue` for `token`.
/// Each book file and cover is downloaded, independently verified, and
/// installed separately so one unavailable or corrupt item never blocks other
/// books or covers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_download_queue<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    observed_account_id: Option<&str>,
    force_retry_failed: bool,
    recheck_pending_placeholders: bool,
    now: i64,
    abort_flag: Option<&AtomicBool>,
    mut hook: Option<&mut InstallBoundaryHook<'_>>,
) -> ReconcileResult<DownloadPassSummary> {
    check_not_aborted(abort_flag)?;
    if let Some(observed) = observed_account_id {
        if observed != token.destination.account_id {
            return Err(ReconcileError::Publish(
                DurablePublishError::AccountMismatch {
                    expected: token.destination.account_id.clone(),
                    observed: Some(observed.to_string()),
                },
            ));
        }
    }

    let mut summary = DownloadPassSummary::default();

    let (recovered, rec_affected) = recover_interrupted_downloads(db, token, runtime_mode, now)?;
    summary.recovered_from_interruption = recovered;
    summary.affected.merge_from(&rec_affected);

    let queue = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let rows = load_download_queue_on(&tx, &token.destination)?;
        tx.commit()?;
        rows
    };

    for entry in queue {
        check_not_aborted(abort_flag)?;
        let res = download_and_install_one(
            db,
            token,
            runtime_mode,
            provider,
            observed_account_id,
            &entry,
            force_retry_failed,
            recheck_pending_placeholders,
            now,
            abort_flag,
            hook.as_deref_mut(),
        )?;
        match res {
            SingleDownloadResult::InstalledBook => {
                summary.installed_books += 1;
                summary.affected.book_ids.insert(entry.book_id.clone());
                summary.affected.book_file_ids.insert(entry.book_id);
            }
            SingleDownloadResult::InstalledCover => {
                summary.installed_covers += 1;
                summary.affected.book_ids.insert(entry.book_id.clone());
                summary.affected.cover_book_ids.insert(entry.book_id);
            }
            SingleDownloadResult::WaitingPlaceholder { next_retry_at } => {
                summary.pending_placeholders += 1;
                summary.earliest_placeholder_recheck_at = Some(
                    summary
                        .earliest_placeholder_recheck_at
                        .map_or(next_retry_at, |cur| cur.min(next_retry_at)),
                );
                if entry.status == DownloadStatus::Failed {
                    summary.affected.book_ids.insert(entry.book_id);
                }
            }
            SingleDownloadResult::Failed => {
                summary.failed += 1;
                summary.affected.book_ids.insert(entry.book_id);
            }
            SingleDownloadResult::SkippedBackoff => summary.skipped_backoff += 1,
            SingleDownloadResult::SkippedCancelled => summary.skipped_cancelled += 1,
            SingleDownloadResult::SkippedStale => summary.skipped_stale += 1,
        }
    }

    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn download_and_install_one<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    observed_account_id: Option<&str>,
    entry: &DownloadQueueEntry,
    force_retry_failed: bool,
    recheck_pending_placeholders: bool,
    now: i64,
    abort_flag: Option<&AtomicBool>,
    mut hook: Option<&mut InstallBoundaryHook<'_>>,
) -> ReconcileResult<SingleDownloadResult> {
    match entry.status {
        DownloadStatus::Cancelled => return Ok(SingleDownloadResult::SkippedCancelled),
        DownloadStatus::Failed => {
            if !force_retry_failed && entry.next_retry_at.is_some_and(|next| now < next) {
                return Ok(SingleDownloadResult::SkippedBackoff);
            }
        }
        DownloadStatus::Pending => {
            if !force_retry_failed
                && !recheck_pending_placeholders
                && entry.next_retry_at.is_some_and(|next| now < next)
            {
                return Ok(SingleDownloadResult::WaitingPlaceholder {
                    next_retry_at: entry.next_retry_at.unwrap_or(now),
                });
            }
        }
        DownloadStatus::InProgress => {}
    }

    // Check if an existing recovered staged file already verifies cleanly
    // outside the lock (resume after crash at `AfterVerifyBeforeInstall`).
    let pre_verified_staged = entry.staged_rel_path.as_deref().and_then(|rel| {
        if validate_download_staged_rel_path(rel).is_ok() {
            let abs = db.data_dir.join(rel);
            if abs.exists()
                && verify_blob_file_streaming(
                    &entry.object_key,
                    &abs,
                    &entry.digest,
                    entry.byte_length,
                )
                .is_ok()
            {
                return Some(rel.to_string());
            }
        }
        None
    });

    let staged_rel_path = pre_verified_staged
        .clone()
        .unwrap_or_else(|| format!("{STAGING_DOWNLOADS_REL_DIR}/dl-{}.tmp", Uuid::new_v4()));

    // Phase A: Claim in one short `BEGIN IMMEDIATE` transaction (NO provider I/O).
    let (claimed, old_staged_to_remove) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;

        let current_row: Option<(String, String, i64, String, Option<String>)> = tx
            .query_row(
                "SELECT status, digest, byte_length, object_key, staged_rel_path
                 FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((cur_status, cur_digest, cur_len, cur_key, old_staged)) = current_row else {
            tx.commit()?;
            return Ok(SingleDownloadResult::SkippedStale);
        };
        if cur_status == "cancelled" {
            tx.commit()?;
            return Ok(SingleDownloadResult::SkippedCancelled);
        }
        if cur_digest != entry.digest.as_prefixed_str()
            || cur_len != entry.byte_length as i64
            || cur_key != entry.object_key.as_str()
        {
            tx.commit()?;
            return Ok(SingleDownloadResult::SkippedStale);
        }
        validate_queue_blob_key(&token.destination, &entry.digest, &entry.object_key)?;

        // Re-check current live book reference before starting provider I/O.
        if !book_still_expects_asset_on(
            &tx,
            &entry.book_id,
            entry.asset_kind,
            &entry.digest,
            entry.byte_length,
        )? {
            tx.execute(
                "DELETE FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
            )?;
            tx.commit()?;
            drop(conn);
            remove_owned_staged_download(&db.data_dir, old_staged.as_deref());
            return Ok(SingleDownloadResult::SkippedStale);
        }

        tx.execute(
            "UPDATE sync_download_queue
             SET status = 'in_progress', staged_rel_path = ?1, updated_at = ?2
             WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5
               AND book_id = ?6 AND asset_kind = ?7",
            params![
                staged_rel_path,
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                entry.book_id,
                entry.asset_kind.as_str(),
            ],
        )?;
        tx.commit()?;
        let cleanup = old_staged.filter(|old| old != &staged_rel_path);
        (true, cleanup)
    };
    debug_assert!(claimed);
    remove_owned_staged_download(&db.data_dir, old_staged_to_remove.as_deref());

    invoke_hook(
        hook.as_deref_mut(),
        InstallBoundary::AfterClaimBeforeFetch,
        &entry.book_id,
        entry.asset_kind,
    )?;

    // Phase B: Fetch and independently verify bytes OUTSIDE any SQLite write lock.
    let abs_staged_path = db.data_dir.join(&staged_rel_path);
    if pre_verified_staged.is_none() {
        fs::create_dir_all(db.data_dir.join(STAGING_DOWNLOADS_REL_DIR))?;
        if let Err(err) = provider.get_to_file(&entry.object_key, &abs_staged_path) {
            let _ = fs::remove_file(&abs_staged_path);
            if let Some(wait_reason) = is_acknowledged_placeholder_wait(&err) {
                let was_concurrency_deferred = entry.status == DownloadStatus::Pending
                    && entry.last_error.as_deref() == Some(CONCURRENCY_DEFER_REASON);
                let is_concurrency_deferred = wait_reason == CONCURRENCY_DEFER_REASON;
                let admitted_after_concurrency_wait =
                    was_concurrency_deferred && !is_concurrency_deferred;

                // On early checks (e.g. unrelated RemoteNotification bursts
                // arriving before `next_retry_at`), preserve the existing
                // attempt count and backoff deadline unless a concurrency-queued
                // item just transitioned into an admitted download slot.
                if !force_retry_failed
                    && !admitted_after_concurrency_wait
                    && entry.status == DownloadStatus::Pending
                {
                    if let Some(existing_next) = entry.next_retry_at {
                        if now < existing_next {
                            if restore_download_placeholder_pending_unchanged(
                                db,
                                token,
                                runtime_mode,
                                &entry.book_id,
                                entry.asset_kind,
                                &staged_rel_path,
                                entry.attempt_count,
                                existing_next,
                                wait_reason,
                                now,
                            )? {
                                return Ok(SingleDownloadResult::WaitingPlaceholder {
                                    next_retry_at: existing_next,
                                });
                            }
                            return Ok(SingleDownloadResult::SkippedStale);
                        }
                    }
                }

                // Do not charge a newly admitted download for prior
                // `DeferredConcurrencyLimit` queue checks when it had no slot.
                let prior_placeholder_attempts = if entry.status == DownloadStatus::Pending
                    && !admitted_after_concurrency_wait
                {
                    entry.attempt_count
                } else {
                    0
                };
                let max_attempts = if is_concurrency_deferred {
                    MAX_CONCURRENCY_DEFER_ATTEMPTS
                } else {
                    MAX_PLACEHOLDER_PENDING_ATTEMPTS
                };

                if prior_placeholder_attempts < max_attempts {
                    if let Some(next_retry_at) = record_download_placeholder_pending(
                        db,
                        token,
                        runtime_mode,
                        &entry.book_id,
                        entry.asset_kind,
                        &staged_rel_path,
                        prior_placeholder_attempts,
                        wait_reason,
                        now,
                    )? {
                        return Ok(SingleDownloadResult::WaitingPlaceholder { next_retry_at });
                    }
                    return Ok(SingleDownloadResult::SkippedStale);
                }
                let reason = format!("placeholder_pending_timeout: {wait_reason}");
                record_download_failure(
                    db,
                    token,
                    runtime_mode,
                    &entry.book_id,
                    entry.asset_kind,
                    &staged_rel_path,
                    entry.attempt_count,
                    &reason,
                    now,
                )?;
                return Ok(SingleDownloadResult::Failed);
            }
            let reason = match err {
                ProviderError::NotFound { .. } => {
                    format!("remote blob unavailable: {}", entry.object_key)
                }
                other => other.to_string(),
            };
            record_download_failure(
                db,
                token,
                runtime_mode,
                &entry.book_id,
                entry.asset_kind,
                &staged_rel_path,
                entry.attempt_count,
                &reason,
                now,
            )?;
            return Ok(SingleDownloadResult::Failed);
        }
    }

    invoke_hook(
        hook.as_deref_mut(),
        InstallBoundary::AfterFetchBeforeVerify,
        &entry.book_id,
        entry.asset_kind,
    )?;

    // Independent verification: exact byte length, exact SHA-256 digest, and
    // forbidden SQLite/WAL/journal magic-header rejection.
    if let Err(verify_err) = verify_blob_file_streaming(
        &entry.object_key,
        &abs_staged_path,
        &entry.digest,
        entry.byte_length,
    ) {
        let _ = fs::remove_file(&abs_staged_path);
        let reason = format!("blob verification failed: {verify_err}");
        record_download_failure(
            db,
            token,
            runtime_mode,
            &entry.book_id,
            entry.asset_kind,
            &staged_rel_path,
            entry.attempt_count,
            &reason,
            now,
        )?;
        return Ok(SingleDownloadResult::Failed);
    }

    if entry.asset_kind == AssetKind::BookFile {
        if let Err(sync_err) = sync_staged_file_to_disk(&abs_staged_path) {
            let _ = fs::remove_file(&abs_staged_path);
            let reason = format!("failed to fsync staged book download: {sync_err}");
            record_download_failure(
                db,
                token,
                runtime_mode,
                &entry.book_id,
                entry.asset_kind,
                &staged_rel_path,
                entry.attempt_count,
                &reason,
                now,
            )?;
            return Ok(SingleDownloadResult::Failed);
        }
    }

    invoke_hook(
        hook.as_deref_mut(),
        InstallBoundary::AfterVerifyBeforeInstall,
        &entry.book_id,
        entry.asset_kind,
    )?;

    // Check outside any write lock whether the entry was cancelled or replaced
    // during `AfterVerifyBeforeInstall` (since `cancel_download` intentionally
    // removes the staged temp file).
    {
        let conn = db.reader();
        let cur_q: Option<(String, String, i64, String, Option<String>)> = conn
            .query_row(
                "SELECT status, digest, byte_length, object_key, staged_rel_path
                 FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        match cur_q {
            None => {
                let _ = fs::remove_file(&abs_staged_path);
                return Ok(SingleDownloadResult::SkippedStale);
            }
            Some((st, _, _, _, _)) if st == "cancelled" => {
                let _ = fs::remove_file(&abs_staged_path);
                return Ok(SingleDownloadResult::SkippedCancelled);
            }
            Some((st, d, l, k, sp))
                if st != "in_progress"
                    || d != entry.digest.as_prefixed_str()
                    || l != entry.byte_length as i64
                    || k != entry.object_key.as_str()
                    || sp.as_deref() != Some(staged_rel_path.as_str()) =>
            {
                let _ = fs::remove_file(&abs_staged_path);
                return Ok(SingleDownloadResult::SkippedStale);
            }
            Some(_) => {}
        }
    }

    // Re-verify the staged file AFTER `AfterVerifyBeforeInstall` (and fsync for
    // book files) so any modification, truncation, or removal before
    // installation fails this asset durably without damaging any readable copy
    // and lets independent queue items continue.
    let (cover_bytes, book_staged_stamp) = match entry.asset_kind {
        AssetKind::Cover => {
            let bytes = match fs::read(&abs_staged_path) {
                Ok(b) => b,
                Err(err) => {
                    let _ = fs::remove_file(&abs_staged_path);
                    let reason = format!("staged cover unreadable before install: {err}");
                    record_download_failure(
                        db,
                        token,
                        runtime_mode,
                        &entry.book_id,
                        entry.asset_kind,
                        &staged_rel_path,
                        entry.attempt_count,
                        &reason,
                        now,
                    )?;
                    return Ok(SingleDownloadResult::Failed);
                }
            };
            if bytes.is_empty()
                || bytes.len() as u64 != entry.byte_length
                || Sha256Digest::from_bytes(&bytes) != entry.digest
                || check_blob_payload_allowed(&entry.object_key, &bytes).is_err()
            {
                let _ = fs::remove_file(&abs_staged_path);
                record_download_failure(
                    db,
                    token,
                    runtime_mode,
                    &entry.book_id,
                    entry.asset_kind,
                    &staged_rel_path,
                    entry.attempt_count,
                    "staged cover bytes changed or failed verification before install",
                    now,
                )?;
                return Ok(SingleDownloadResult::Failed);
            }
            (Some(bytes), None)
        }
        AssetKind::BookFile => {
            let stamp_res: Result<VerifiedStagedStamp, String> = (|| {
                let stamp_before = capture_regular_file_stamp(&abs_staged_path)
                    .map_err(|e| format!("staged file unavailable before install: {e}"))?;
                verify_blob_file_streaming(
                    &entry.object_key,
                    &abs_staged_path,
                    &entry.digest,
                    entry.byte_length,
                )
                .map_err(|e| format!("staged file changed before install: {e}"))?;
                sync_staged_file_to_disk(&abs_staged_path)
                    .map_err(|e| format!("staged file sync failed before install: {e}"))?;
                let stamp_after = capture_regular_file_stamp(&abs_staged_path)
                    .map_err(|e| format!("staged file stat failed after sync: {e}"))?;
                if stamp_before != stamp_after || stamp_after.byte_length != entry.byte_length {
                    return Err(
                        "staged file changed concurrently during pre-install verification".into(),
                    );
                }
                Ok(stamp_after)
            })();
            match stamp_res {
                Ok(stamp) => (None, Some(stamp)),
                Err(reason) => {
                    let _ = fs::remove_file(&abs_staged_path);
                    record_download_failure(
                        db,
                        token,
                        runtime_mode,
                        &entry.book_id,
                        entry.asset_kind,
                        &staged_rel_path,
                        entry.attempt_count,
                        &reason,
                        now,
                    )?;
                    return Ok(SingleDownloadResult::Failed);
                }
            }
        }
    };

    // Phase C: Re-verify active binding, account, queue status (not cancelled),
    // exclusive file path ownership, and current live book reference inside
    // `BEGIN IMMEDIATE`, then install atomically!
    enum PhaseCOutcome {
        Installed(SingleDownloadResult),
        FailedDurable(String),
    }

    let phase_c = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;

        if let Some(observed) = observed_account_id {
            if observed != token.destination.account_id {
                let _ = fs::remove_file(&abs_staged_path);
                return Err(ReconcileError::Publish(
                    DurablePublishError::AccountMismatch {
                        expected: token.destination.account_id.clone(),
                        observed: Some(observed.to_string()),
                    },
                ));
            }
        }

        if let Err(abort_err) = check_not_aborted(abort_flag) {
            let _ = fs::remove_file(&abs_staged_path);
            return Err(abort_err.into());
        }
        if let Err(binding_err) = verify_active_binding_on(&tx, token, runtime_mode) {
            let _ = fs::remove_file(&abs_staged_path);
            return Err(binding_err.into());
        }

        // Re-check queue row (respecting mid-download cancellation, replacement,
        // or tampered object_key).
        let qrow: Option<(String, String, i64, String, Option<String>)> = tx
            .query_row(
                "SELECT status, digest, byte_length, object_key, staged_rel_path
                 FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((q_status, q_digest, q_len, q_key, q_staged)) = qrow else {
            tx.commit()?;
            drop(conn);
            let _ = fs::remove_file(&abs_staged_path);
            return Ok(SingleDownloadResult::SkippedStale);
        };
        if q_status == "cancelled" {
            tx.commit()?;
            drop(conn);
            let _ = fs::remove_file(&abs_staged_path);
            return Ok(SingleDownloadResult::SkippedCancelled);
        }
        if q_status != "in_progress"
            || q_digest != entry.digest.as_prefixed_str()
            || q_len != entry.byte_length as i64
            || q_key != entry.object_key.as_str()
            || q_staged.as_deref() != Some(staged_rel_path.as_str())
        {
            tx.commit()?;
            drop(conn);
            let _ = fs::remove_file(&abs_staged_path);
            return Ok(SingleDownloadResult::SkippedStale);
        }
        validate_queue_blob_key(&token.destination, &entry.digest, &entry.object_key)?;

        // Re-check book is STILL alive and STILL expects this exact blob!
        let book_row: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT b.file_path, sb.is_deleted, sb.record_json
                 FROM books b
                 INNER JOIN sync_books sb ON sb.id = b.id
                 WHERE b.id = ?1",
                params![entry.book_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((cur_file_path, is_deleted, record_json)) = book_row else {
            tx.execute(
                "DELETE FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
            )?;
            tx.commit()?;
            drop(conn);
            let _ = fs::remove_file(&abs_staged_path);
            return Ok(SingleDownloadResult::SkippedStale);
        };
        let rec: BookRecord = serde_json::from_str(&record_json)
            .map_err(|e| ReconcileError::CorruptState(format!("parse sync_books: {e}")))?;
        let still_matches = is_deleted == 0
            && match entry.asset_kind {
                AssetKind::BookFile => {
                    rec.file_ref.digest == entry.digest.as_prefixed_str()
                        && rec.file_ref.byte_length == entry.byte_length
                }
                AssetKind::Cover => rec.cover_ref.as_ref().is_some_and(|c| {
                    c.digest == entry.digest.as_prefixed_str() && c.byte_length == entry.byte_length
                }),
            };
        if !still_matches {
            tx.execute(
                "DELETE FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
            )?;
            tx.commit()?;
            drop(conn);
            let _ = fs::remove_file(&abs_staged_path);
            return Ok(SingleDownloadResult::SkippedStale);
        }

        let phase_outcome = match entry.asset_kind {
            AssetKind::BookFile => {
                // Verify exclusive ownership of target path across ALL other
                // rows in `books` (case-insensitively) so damaged or aliased
                // rows can never overwrite another book's readable file.
                let other_canonical_paths: BTreeSet<String> = {
                    let mut stmt = tx.prepare("SELECT file_path FROM books WHERE id != ?1")?;
                    let rows = stmt
                        .query_map(params![entry.book_id], |r| r.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    rows.into_iter().map(|p| canonical_rel_path_key(&p)).collect()
                };

                let target_rel = if is_safe_book_rel_path(&cur_file_path)
                    && !other_canonical_paths.contains(&canonical_rel_path_key(&cur_file_path))
                {
                    let abs_cur = db.resolve_path(&cur_file_path);
                    let cur_is_symlink = fs::symlink_metadata(&abs_cur)
                        .ok()
                        .is_some_and(|m| m.file_type().is_symlink());
                    if cur_is_symlink {
                        allocate_distinct_book_rel_path(
                            &entry.book_id,
                            rec.format,
                            &other_canonical_paths,
                            Some(&db.data_dir),
                        )
                    } else {
                        cur_file_path.clone()
                    }
                } else {
                    allocate_distinct_book_rel_path(
                        &entry.book_id,
                        rec.format,
                        &other_canonical_paths,
                        Some(&db.data_dir),
                    )
                };

                let expected_stamp = book_staged_stamp
                    .as_ref()
                    .expect("book_staged_stamp captured above");
                let current_stamp = capture_regular_file_stamp(&abs_staged_path);
                if current_stamp.as_ref().ok() != Some(expected_stamp) {
                    PhaseCOutcome::FailedDurable(
                        "staged book file changed right before atomic rename".to_string(),
                    )
                } else {
                    if let Err(abort_err) = check_not_aborted(abort_flag) {
                        let _ = fs::remove_file(&abs_staged_path);
                        return Err(abort_err.into());
                    }
                    let abs_target = db.resolve_path(&target_rel);
                    match atomic_replace_file(&abs_staged_path, &abs_target) {
                        Ok(()) => {
                            invoke_hook(
                                hook,
                                InstallBoundary::AfterFileRenameBeforeDbCommit,
                                &entry.book_id,
                                entry.asset_kind,
                            )?;
                            // Recheck abort after rename: leave the renamed
                            // file in place and roll back SQLite so existing
                            // crash recovery handles the already-renamed book
                            // cleanly on next pass without losing data.
                            check_not_aborted(abort_flag)?;
                            if cur_file_path != target_rel {
                                tx.execute(
                                    "UPDATE books SET file_path = ?1 WHERE id = ?2",
                                    params![target_rel, entry.book_id],
                                )?;
                            }
                            PhaseCOutcome::Installed(SingleDownloadResult::InstalledBook)
                        }
                        Err(err) => PhaseCOutcome::FailedDurable(format!(
                            "atomic book file install failed: {err}"
                        )),
                    }
                }
            }
            AssetKind::Cover => {
                check_not_aborted(abort_flag)?;
                let bytes = cover_bytes.as_deref().expect("cover_bytes loaded above");
                tx.execute(
                    "UPDATE books SET cover_data = ?1, cover_path = NULL WHERE id = ?2",
                    params![bytes, entry.book_id],
                )?;
                PhaseCOutcome::Installed(SingleDownloadResult::InstalledCover)
            }
        };

        if let PhaseCOutcome::Installed(installed) = phase_outcome {
            record_verified_downloaded_blob_in_tx(
                &tx,
                &token.destination,
                &entry.digest,
                entry.byte_length,
                &entry.object_key,
                now,
            )?;
            tx.execute(
                "DELETE FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    entry.book_id,
                    entry.asset_kind.as_str(),
                ],
            )?;
            check_not_aborted(abort_flag)?;
            tx.commit()?;
            PhaseCOutcome::Installed(installed)
        } else {
            phase_outcome
        }
    };

    match phase_c {
        PhaseCOutcome::Installed(res) => {
            if entry.asset_kind == AssetKind::Cover {
                let _ = fs::remove_file(&abs_staged_path);
            }
            Ok(res)
        }
        PhaseCOutcome::FailedDurable(reason) => {
            let _ = fs::remove_file(&abs_staged_path);
            record_download_failure(
                db,
                token,
                runtime_mode,
                &entry.book_id,
                entry.asset_kind,
                &staged_rel_path,
                entry.attempt_count,
                &reason,
                now,
            )?;
            Ok(SingleDownloadResult::Failed)
        }
    }
}

fn book_still_expects_asset_on(
    tx: &Transaction<'_>,
    book_id: &str,
    kind: AssetKind,
    digest: &Sha256Digest,
    byte_length: u64,
) -> ReconcileResult<bool> {
    let row: Option<(i64, String)> = tx
        .query_row(
            "SELECT sb.is_deleted, sb.record_json
             FROM books b
             INNER JOIN sync_books sb ON sb.id = b.id
             WHERE b.id = ?1",
            params![book_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((is_deleted, record_json)) = row else {
        return Ok(false);
    };
    if is_deleted != 0 {
        return Ok(false);
    }
    let rec: BookRecord = serde_json::from_str(&record_json)
        .map_err(|e| ReconcileError::CorruptState(format!("parse sync_books: {e}")))?;
    Ok(match kind {
        AssetKind::BookFile => {
            rec.file_ref.digest == digest.as_prefixed_str()
                && rec.file_ref.byte_length == byte_length
        }
        AssetKind::Cover => rec
            .cover_ref
            .as_ref()
            .is_some_and(|c| c.digest == digest.as_prefixed_str() && c.byte_length == byte_length),
    })
}

#[allow(clippy::too_many_arguments)]
fn restore_download_placeholder_pending_unchanged(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    book_id: &str,
    asset_kind: AssetKind,
    claimed_staged_rel: &str,
    attempt_count: u64,
    next_retry_at: i64,
    reason: &str,
    now: i64,
) -> ReconcileResult<bool> {
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    if verify_active_binding_on(&tx, token, runtime_mode).is_err() {
        return Ok(false);
    }
    let rows = tx.execute(
        "UPDATE sync_download_queue
         SET status = 'pending', attempt_count = ?1, next_retry_at = ?2,
             staged_rel_path = NULL, last_error = ?3, updated_at = ?4
         WHERE provider = ?5 AND account_id = ?6 AND library_id = ?7
           AND book_id = ?8 AND asset_kind = ?9
           AND status = 'in_progress' AND staged_rel_path = ?10",
        params![
            attempt_count as i64,
            next_retry_at,
            reason,
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            book_id,
            asset_kind.as_str(),
            claimed_staged_rel,
        ],
    )?;
    tx.commit()?;
    Ok(rows > 0)
}

#[allow(clippy::too_many_arguments)]
fn record_download_placeholder_pending(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    book_id: &str,
    asset_kind: AssetKind,
    claimed_staged_rel: &str,
    prior_attempts: u64,
    reason: &str,
    now: i64,
) -> ReconcileResult<Option<i64>> {
    let next_attempts = prior_attempts.saturating_add(1);
    let next_retry_at = now.saturating_add(compute_placeholder_recheck_backoff_ms(next_attempts));

    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    if verify_active_binding_on(&tx, token, runtime_mode).is_err() {
        return Ok(None);
    }
    let rows = tx.execute(
        "UPDATE sync_download_queue
         SET status = 'pending', attempt_count = ?1, next_retry_at = ?2,
             staged_rel_path = NULL, last_error = ?3, updated_at = ?4
         WHERE provider = ?5 AND account_id = ?6 AND library_id = ?7
           AND book_id = ?8 AND asset_kind = ?9
           AND status = 'in_progress' AND staged_rel_path = ?10",
        params![
            next_attempts as i64,
            next_retry_at,
            reason,
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            book_id,
            asset_kind.as_str(),
            claimed_staged_rel,
        ],
    )?;
    tx.commit()?;
    Ok((rows > 0).then_some(next_retry_at))
}

#[allow(clippy::too_many_arguments)]
fn record_download_failure(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    book_id: &str,
    asset_kind: AssetKind,
    claimed_staged_rel: &str,
    prior_attempts: u64,
    reason: &str,
    now: i64,
) -> ReconcileResult<()> {
    let next_attempts = prior_attempts.saturating_add(1);
    let next_retry_at = now.saturating_add(compute_retry_backoff_ms(next_attempts));

    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    if verify_active_binding_on(&tx, token, runtime_mode).is_err() {
        return Ok(());
    }
    tx.execute(
        "UPDATE sync_download_queue
         SET status = 'failed', attempt_count = ?1, next_retry_at = ?2,
             staged_rel_path = NULL, last_error = ?3, updated_at = ?4
         WHERE provider = ?5 AND account_id = ?6 AND library_id = ?7
           AND book_id = ?8 AND asset_kind = ?9
           AND status = 'in_progress' AND staged_rel_path = ?10",
        params![
            next_attempts as i64,
            next_retry_at,
            reason,
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            book_id,
            asset_kind.as_str(),
            claimed_staged_rel,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn invoke_hook(
    hook: Option<&mut InstallBoundaryHook<'_>>,
    boundary: InstallBoundary,
    book_id: &str,
    asset_kind: AssetKind,
) -> ReconcileResult<()> {
    if let Some(cb) = hook {
        if let Err(reason) = cb(boundary, Some((book_id, asset_kind))) {
            return Err(ReconcileError::InterruptedAtBoundary {
                boundary,
                book_id: Some(book_id.to_string()),
                asset_kind: Some(asset_kind),
                reason,
            });
        }
    }
    Ok(())
}

/// Durably cancel one queued or in-progress download without disturbing any
/// already-installed readable book file or cover.
pub fn cancel_download(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    book_id: &str,
    asset_kind: AssetKind,
) -> ReconcileResult<bool> {
    let now = chrono::Utc::now().timestamp_millis();
    let (changed, staged_to_clean) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let staged: Option<String> = tx
            .query_row(
                "SELECT staged_rel_path FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND book_id = ?4 AND asset_kind = ?5",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    book_id,
                    asset_kind.as_str(),
                ],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let rows = tx.execute(
            "UPDATE sync_download_queue
             SET status = 'cancelled', staged_rel_path = NULL, next_retry_at = NULL,
                 last_error = 'cancelled', updated_at = ?1
             WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
               AND book_id = ?5 AND asset_kind = ?6",
            params![
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                book_id,
                asset_kind.as_str(),
            ],
        )?;
        tx.commit()?;
        (rows > 0, staged)
    };
    remove_owned_staged_download(&db.data_dir, staged_to_clean.as_deref());
    Ok(changed)
}

/// Durably cancel all queued or in-progress downloads for `token` while keeping
/// all existing readable book files and covers intact.
pub fn cancel_all_downloads(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
) -> ReconcileResult<usize> {
    let now = chrono::Utc::now().timestamp_millis();
    let (count, staged_paths) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let staged: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT staged_rel_path FROM sync_download_queue
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND staged_rel_path IS NOT NULL",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let rows = tx.execute(
            "UPDATE sync_download_queue
             SET status = 'cancelled', staged_rel_path = NULL, next_retry_at = NULL,
                 last_error = 'cancelled', updated_at = ?1
             WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
               AND status != 'cancelled'",
            params![
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
        )?;
        tx.commit()?;
        (rows, staged)
    };
    for rel in staged_paths {
        remove_owned_staged_download(&db.data_dir, Some(&rel));
    }
    Ok(count)
}

/// Durably re-enable one pending, failed, or cancelled download for immediate
/// retry with a fresh bounded placeholder-wait window.
pub fn retry_download(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    book_id: &str,
    asset_kind: AssetKind,
) -> ReconcileResult<bool> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    let rows = tx.execute(
        "UPDATE sync_download_queue
         SET status = 'pending', attempt_count = 0, next_retry_at = NULL,
             last_error = NULL, updated_at = ?1
         WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
           AND book_id = ?5 AND asset_kind = ?6
           AND status IN ('pending', 'failed', 'cancelled')",
        params![
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            book_id,
            asset_kind.as_str(),
        ],
    )?;
    tx.commit()?;
    Ok(rows > 0)
}

/// Durably re-enable all failed (and optionally cancelled) downloads and clear
/// any pending placeholder re-check backoff for immediate retry.
pub fn retry_all_downloads(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    include_cancelled: bool,
) -> ReconcileResult<usize> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    let sql = if include_cancelled {
        "UPDATE sync_download_queue
         SET status = 'pending', attempt_count = 0, next_retry_at = NULL,
             last_error = NULL, updated_at = ?1
         WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
           AND status IN ('pending', 'failed', 'cancelled')"
    } else {
        "UPDATE sync_download_queue
         SET status = 'pending', attempt_count = 0, next_retry_at = NULL,
             last_error = NULL, updated_at = ?1
         WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
           AND (status = 'failed' OR (status = 'pending' AND next_retry_at IS NOT NULL))"
    };
    let rows = tx.execute(
        sql,
        params![
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
        ],
    )?;
    tx.commit()?;
    Ok(rows)
}

/// Inspect all durable download queue rows for `dest`.
pub fn load_download_queue(
    db: &Db,
    dest: &DestinationKey,
) -> ReconcileResult<Vec<DownloadQueueEntry>> {
    let conn = db.reader();
    ensure_reconcile_schema_ready_on(&conn)?;
    load_download_queue_on(&conn, dest)
}
