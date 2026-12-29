//! Offline reconciliation, receive, binary installation, local integrity
//! repair, and safe local-writer pruning (#370 M3c).
//!
//! Reuses M2 (`sync::merge`), M3a (`sync::identity`, `sync::capture`,
//! `sync::blob`), and M3b (`sync::format`, `sync::publish`) over migration 017
//! (`sync_writer_receive_state`, `sync_download_queue`, `sync_reconcile_state`)
//! while keeping production sync dormant and rejecting
//! `ProtectionMode::UnencryptedTestDraft` outside
//! `PublicationRuntimeMode::OfflineSimulator`.

mod downloads;
mod project;
mod prune;
mod receive;

#[cfg(test)]
mod tests;

use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use thiserror::Error;

use crate::db::Db;
use crate::error::AppError;
use crate::sync::capture::{list_dirty_revisions_on, load_replica_state_on};
use crate::sync::format::{FormatError, LibraryId, ObjectKey, Sha256Digest};
use crate::sync::identity::{ensure_or_rotate_identity, CaptureState};
use crate::sync::merge::{MergeError, WriterId};
use crate::sync::publish::{
    check_not_aborted, ensure_publication_schema_ready_on, load_staged_generation_summary_on,
    publish_cycle_with_remote_check_and_abort, verify_active_binding_on, BindingToken,
    DestinationKey, DurablePublishError, ProviderError, ProviderResult, PublishCycleOutcome,
    PublicationRuntimeMode, SyncObjectProvider,
};

pub use downloads::{
    cancel_all_downloads, cancel_download, load_download_queue, retry_all_downloads,
    retry_download, AssetKind, DownloadPassSummary, DownloadQueueEntry, DownloadStatus,
    InstallBoundary, InstallBoundaryHook,
};
pub use project::AffectedIds;
pub use prune::{prune_local_writer_history, PruneOutcome, RETAINED_CONFIRMED_GENERATIONS};
#[cfg(test)]
pub(crate) use prune::prune_local_writer_history_with_hook;
pub use receive::ReceiveOutcome;

pub(crate) use downloads::{
    process_download_queue, remove_owned_staged_downloads, sync_download_queue_in_tx,
};
pub(crate) use project::{
    allocate_distinct_book_rel_path, apply_projection_in_tx, canonical_rel_path_key,
    inspect_local_assets, is_safe_book_rel_path,
    unlink_deleted_book_files_after_commit,
};
use receive::{load_writer_receive_states_on, receive_remote_updates};

/// Minimum SQLite schema version required by M3c reconciliation.
pub const RECONCILE_SCHEMA_VERSION: i64 = 17;

const REQUIRED_M3C_TABLES: &[&str] = &[
    "sync_writer_receive_state",
    "sync_download_queue",
    "sync_reconcile_state",
];

#[derive(Debug, Error)]
pub enum ReconcileError {
    #[error("reconciliation database schema v{actual} requires v{expected}")]
    SchemaNotReady { actual: i64, expected: i64 },
    #[error("stale callback rejected: {reason}")]
    StaleCallback { reason: String },
    #[error("remote library uses unsupported format or protection mode at {object_key}: {detail}")]
    RemoteFormatUnsupported { object_key: String, detail: String },
    #[error("interrupted at install boundary {boundary:?} ({reason})")]
    InterruptedAtBoundary {
        boundary: InstallBoundary,
        book_id: Option<String>,
        asset_kind: Option<AssetKind>,
        reason: String,
    },
    #[error("publication error: {0}")]
    Publish(#[from] DurablePublishError),
    #[error("format error: {0}")]
    Format(#[from] FormatError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("merge error: {0}")]
    Merge(#[from] MergeError),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("application error: {0}")]
    App(#[from] AppError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt reconciliation state: {0}")]
    CorruptState(String),
}

pub type ReconcileResult<T> = Result<T, ReconcileError>;

/// Trigger source driving a reconciliation pass (actual host lifecycle wiring
/// belongs to M4b; all trigger paths are exercised offline here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileTrigger {
    Launch,
    Resume,
    RemoteNotification,
    McpNotify,
    Periodic,
    Manual,
    Repair,
}

impl ReconcileTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Resume => "resume",
            Self::RemoteNotification => "remote_notification",
            Self::McpNotify => "mcp_notify",
            Self::Periodic => "periodic",
            Self::Manual => "manual",
            Self::Repair => "repair",
        }
    }
}

/// Tuning options for one reconciliation pass.
#[derive(Debug, Clone)]
pub struct ReconcileOptions {
    /// Observed active provider account identity; when `Some`, verified
    /// against `token.destination.account_id` before any read or write.
    pub observed_account_id: Option<String>,
    /// Optional deterministic timestamp override (unix ms) for backoff/receipt tests.
    pub now_ms: Option<i64>,
    /// Retry failed downloads even before their backoff timer expires.
    pub force_retry_failed: bool,
    /// Re-enable previously user-cancelled downloads.
    pub retry_cancelled: bool,
    /// Verify actual local visible rows, book files, and covers even after a
    /// successful receipt (defaults to `true`).
    pub verify_local_integrity: bool,
    /// Optional lock-free session invalidation flag checked inside pre-commit
    /// transactions so a stopped/disconnected/account-changed pass cannot
    /// install files, commit receipts, clear dirty revisions, or advance
    /// `last_verified_sync_at`.
    pub abort_flag: Option<Arc<AtomicBool>>,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            observed_account_id: None,
            now_ms: None,
            force_retry_failed: false,
            retry_cancelled: false,
            verify_local_integrity: true,
            abort_flag: None,
        }
    }
}

/// Durable snapshot of one writer's receive receipt and incomplete marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterReceiveState {
    pub writer_id: WriterId,
    pub last_applied_generation: u64,
    pub last_applied_manifest_key: Option<ObjectKey>,
    pub last_applied_manifest_digest: Option<Sha256Digest>,
    pub highest_seen_generation: u64,
    pub pending_incomplete_generation: Option<u64>,
    pub pending_incomplete_reason: Option<String>,
    pub updated_at: i64,
}

/// Durable snapshot of destination-level reconciliation state (`sync_reconcile_state`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileStateRecord {
    pub destination: DestinationKey,
    pub last_verified_sync_at: Option<i64>,
    pub last_attempt_at: Option<i64>,
    pub last_trigger: Option<String>,
    pub last_mcp_notify_mtime_ms: Option<i64>,
    pub last_mcp_notify_len: Option<u64>,
    pub last_mcp_notify_digest: Option<Sha256Digest>,
    pub last_pruned_writer_id: Option<WriterId>,
    pub last_pruned_generation: u64,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

/// Summary of the local integrity recheck & repair sub-step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepairOutcome {
    pub affected: AffectedIds,
    pub enqueued_repairs: usize,
}

/// Complete outcome of one end-to-end reconciliation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub trigger: ReconcileTrigger,
    pub mcp_notify_recovered: bool,
    pub receive: ReceiveOutcome,
    pub repair: RepairOutcome,
    pub downloads: DownloadPassSummary,
    pub publish: PublishCycleOutcome,
    pub prune: PruneOutcome,
    pub affected: AffectedIds,
    /// Unexpected sibling libraries discovered under `v2/libraries/` other than
    /// the bound destination library. Non-empty reports ambiguity and prevents
    /// `verified_complete` / `last_verified_sync_at` from advancing.
    pub sibling_libraries: Vec<LibraryId>,
    /// True when the provider observed unresolved remote placeholders or
    /// delayed items under the bound library prefix during this pass.
    pub has_unresolved_placeholders: bool,
    /// Non-`None` when container listing, sibling discovery, or canonical item
    /// status inspection was incomplete or encountered errors/conflicts.
    /// Prevents unsafe publication and prevents `verified_complete` /
    /// `last_verified_sync_at` from advancing while preserving healthy reads.
    pub unresolved_discovery_reason: Option<String>,
    pub verified_complete: bool,
    pub last_verified_sync_at: Option<i64>,
}

pub(crate) fn ensure_reconcile_schema_ready_on(conn: &Connection) -> ReconcileResult<()> {
    ensure_publication_schema_ready_on(conn)?;
    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if version < RECONCILE_SCHEMA_VERSION {
        return Err(ReconcileError::SchemaNotReady {
            actual: version,
            expected: RECONCILE_SCHEMA_VERSION,
        });
    }
    for table in REQUIRED_M3C_TABLES {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(ReconcileError::CorruptState(format!(
                "missing migration 017 table: {table}"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct McpNotifySnapshot {
    mtime_ms: i64,
    byte_length: u64,
    digest: Sha256Digest,
}

fn inspect_mcp_notify_file(db: &Db) -> Option<McpNotifySnapshot> {
    let path = db.data_dir.join(".mcp-notify");
    let meta = fs::metadata(&path).ok()?;
    let bytes = fs::read(&path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some(McpNotifySnapshot {
        mtime_ms,
        byte_length: bytes.len() as u64,
        digest: Sha256Digest::from_bytes(&bytes),
    })
}

/// Inspect persisted destination reconciliation metadata (`sync_reconcile_state`).
pub fn load_reconcile_state(
    db: &Db,
    dest: &DestinationKey,
) -> ReconcileResult<Option<ReconcileStateRecord>> {
    let conn = db.reader();
    ensure_reconcile_schema_ready_on(&conn)?;
    conn.query_row(
        "SELECT last_verified_sync_at, last_attempt_at, last_trigger,
                last_mcp_notify_mtime_ms, last_mcp_notify_len, last_mcp_notify_digest,
                last_pruned_writer_id, last_pruned_generation, last_error, updated_at
         FROM sync_reconcile_state
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, i64>(9)?,
            ))
        },
    )
    .optional()?
    .map(
        |(
            last_verified_sync_at,
            last_attempt_at,
            last_trigger,
            last_mcp_notify_mtime_ms,
            last_mcp_len_i64,
            last_mcp_digest_raw,
            last_pruned_writer_raw,
            last_pruned_i64,
            last_error,
            updated_at,
        )| {
            let last_mcp_notify_len = last_mcp_len_i64
                .map(|v| {
                    u64::try_from(v).map_err(|_| {
                        ReconcileError::CorruptState("negative last_mcp_notify_len".into())
                    })
                })
                .transpose()?;
            let last_mcp_notify_digest = last_mcp_digest_raw
                .map(|raw| Sha256Digest::parse_canonical(&raw))
                .transpose()?;
            let last_pruned_writer_id = last_pruned_writer_raw
                .map(|raw| {
                    WriterId::parse(&raw).map_err(|e| {
                        ReconcileError::CorruptState(format!("last_pruned_writer_id: {e}"))
                    })
                })
                .transpose()?;
            let last_pruned_generation = u64::try_from(last_pruned_i64).map_err(|_| {
                ReconcileError::CorruptState("negative last_pruned_generation".into())
            })?;
            Ok(ReconcileStateRecord {
                destination: dest.clone(),
                last_verified_sync_at,
                last_attempt_at,
                last_trigger,
                last_mcp_notify_mtime_ms,
                last_mcp_notify_len,
                last_mcp_notify_digest,
                last_pruned_writer_id,
                last_pruned_generation,
                last_error,
                updated_at,
            })
        },
    )
    .transpose()
}

/// Inspect per-writer receive state and any incomplete generation markers.
pub fn load_writer_receive_states(
    db: &Db,
    dest: &DestinationKey,
) -> ReconcileResult<Vec<WriterReceiveState>> {
    let conn = db.reader();
    ensure_reconcile_schema_ready_on(&conn)?;
    load_writer_receive_states_on(&conn, dest)
}

/// Recheck actual local visible SQLite rows, book files in `books/`, and covers
/// in `books.cover_data` against durable `sync_*` history (even after a
/// successful receipt). Repairs missing or damaged rows directly from `sync_*`
/// and queues missing or damaged binary assets without wiping the library or
/// resurrecting deleted entities.
pub fn repair_local_integrity(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    retry_cancelled: bool,
    now: i64,
) -> ReconcileResult<RepairOutcome> {
    // 1. Read authoritative sync state and verify local files & covers OUTSIDE
    //    any SQLite write lock.
    let preview_projection = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let state = load_replica_state_on(&tx)?;
        tx.commit()?;
        state.project()
    };

    let local_assets =
        inspect_local_assets(db, &token.destination.library_id, &preview_projection)?;

    // 2. Re-read live `sync_*` inside `BEGIN IMMEDIATE` (preserving any
    //    concurrent desktop/MCP edit), repair visible rows, and sync the
    //    download queue atomically.
    let (apply_res, enqueued_repairs, retired_downloads) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let state = load_replica_state_on(&tx)?;
        let projection = state.project();
        let apply_res = apply_projection_in_tx(&tx, &state, &projection, now)?;

        // Reconcile any newly imported book that arrived concurrently between
        // our out-of-lock file check and this write transaction.
        let mut adjusted_assets = local_assets;
        for book_id in projection.books.keys() {
            let file_seen = adjusted_assets
                .valid_assets
                .contains(&(book_id.clone(), AssetKind::BookFile))
                || adjusted_assets
                    .missing_assets
                    .iter()
                    .any(|m| m.book_id == *book_id && m.asset_kind == AssetKind::BookFile);
            if !file_seen {
                adjusted_assets
                    .valid_assets
                    .insert((book_id.clone(), AssetKind::BookFile));
            }
            let cover_seen = adjusted_assets
                .valid_assets
                .contains(&(book_id.clone(), AssetKind::Cover))
                || adjusted_assets.books_without_cover.contains(book_id)
                || adjusted_assets
                    .missing_assets
                    .iter()
                    .any(|m| m.book_id == *book_id && m.asset_kind == AssetKind::Cover);
            if !cover_seen {
                adjusted_assets
                    .valid_assets
                    .insert((book_id.clone(), AssetKind::Cover));
            }
        }

        let (enqueued, retired_dl) = sync_download_queue_in_tx(
            &tx,
            &token.destination,
            &projection,
            &adjusted_assets,
            retry_cancelled,
            now,
        )?;
        tx.commit()?;
        (apply_res, enqueued, retired_dl)
    };

    remove_owned_staged_downloads(&db.data_dir, &retired_downloads);
    unlink_deleted_book_files_after_commit(db, &apply_res.deleted_book_files);
    Ok(RepairOutcome {
        affected: apply_res.affected,
        enqueued_repairs,
    })
}

/// Run one full offline reconciliation pass (receive -> integrity repair ->
/// binary downloads -> publish -> safe local-writer pruning -> receipt update)
/// with optional deterministic crash/concurrency hooks at every install boundary.
pub fn reconcile_with_hooks<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    trigger: ReconcileTrigger,
    options: &ReconcileOptions,
    hook: Option<&mut InstallBoundaryHook<'_>>,
) -> ReconcileResult<ReconcileReport> {
    reconcile_with_hooks_and_siblings(db, token, runtime_mode, provider, trigger, options, hook, &[])
}

pub(crate) fn reconcile_with_known_siblings<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    trigger: ReconcileTrigger,
    options: &ReconcileOptions,
    known_siblings: &[LibraryId],
) -> ReconcileResult<ReconcileReport> {
    reconcile_with_hooks_and_siblings(
        db,
        token,
        runtime_mode,
        provider,
        trigger,
        options,
        None,
        known_siblings,
    )
}

#[allow(clippy::too_many_arguments)]
fn reconcile_with_hooks_and_siblings<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    trigger: ReconcileTrigger,
    options: &ReconcileOptions,
    mut hook: Option<&mut InstallBoundaryHook<'_>>,
    known_siblings: &[LibraryId],
) -> ReconcileResult<ReconcileReport> {
    let now = options
        .now_ms
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let observed_account = options.observed_account_id.as_deref();

    if let Some(observed) = observed_account {
        if observed != token.destination.account_id {
            return Err(ReconcileError::Publish(
                DurablePublishError::AccountMismatch {
                    expected: token.destination.account_id.clone(),
                    observed: Some(observed.to_string()),
                },
            ));
        }
    }

    let abort_flag = options.abort_flag.as_deref();
    check_not_aborted(abort_flag)?;

    // 0. Ensure schema v17, identity (rotating safely on backup restore), and
    //    active destination binding.
    let local_state = ensure_or_rotate_identity(db)?;
    {
        let conn = db.reader();
        ensure_reconcile_schema_ready_on(&conn)?;
        let _ = verify_active_binding_on(&conn, token, runtime_mode)?;
        if local_state.capture_state != CaptureState::Active {
            return Err(ReconcileError::Publish(
                DurablePublishError::CaptureNotReady {
                    state: local_state.capture_state,
                },
            ));
        }
    }

    // 1. Inspect `.mcp-notify` sentinel state so missed notifications are
    //    detected and recovered on Launch, Resume, Periodic, or Manual passes.
    let mcp_snapshot = inspect_mcp_notify_file(db);
    let prev_reconcile_state = load_reconcile_state(db, &token.destination)?;
    let mcp_notify_changed = match (&mcp_snapshot, &prev_reconcile_state) {
        (Some(cur), Some(prev)) => {
            prev.last_mcp_notify_digest.as_ref() != Some(&cur.digest)
                || prev.last_mcp_notify_mtime_ms != Some(cur.mtime_ms)
                || prev.last_mcp_notify_len != Some(cur.byte_length)
        }
        (Some(_), None) => true,
        (None, _) => false,
    };
    let mcp_notify_recovered = mcp_notify_changed || trigger == ReconcileTrigger::McpNotify;

    let mut total_affected = AffectedIds::default();

    // 2. Receive all compatible complete remote metadata updates atomically
    //    (including direct/relayed fork rotation, prior-writer reconciliation,
    //    visible projection, receipts, and download queueing in ONE tx).
    let receive = match receive_remote_updates(
        db,
        token,
        runtime_mode,
        provider,
        observed_account,
        now,
        abort_flag,
        hook.as_deref_mut(),
    ) {
        Ok(res) => res,
        Err(err) => {
            let err = match err {
                ReconcileError::Publish(DurablePublishError::RemoteFormatUnsupported {
                    object_key,
                    detail,
                }) => ReconcileError::RemoteFormatUnsupported { object_key, detail },
                other => other,
            };
            let _ = record_reconcile_attempt_error(
                db,
                token,
                runtime_mode,
                abort_flag,
                trigger,
                mcp_snapshot.as_ref(),
                &err.to_string(),
                now,
            );
            return Err(err);
        }
    };
    total_affected.merge_from(&receive.affected);
    check_not_aborted(abort_flag)?;

    if let Some(cb) = hook.as_deref_mut() {
        if let Err(reason) = cb(InstallBoundary::AfterMetadataMergeBeforeDownloads, None) {
            return Err(ReconcileError::InterruptedAtBoundary {
                boundary: InstallBoundary::AfterMetadataMergeBeforeDownloads,
                book_id: None,
                asset_kind: None,
                reason,
            });
        }
    }

    // 3. Recheck actual local rows, book files, and covers even after a
    //    successful receipt so missing/damaged data repairs without a wipe.
    let repair = if options.verify_local_integrity || trigger == ReconcileTrigger::Repair {
        check_not_aborted(abort_flag)?;
        let rep = repair_local_integrity(db, token, runtime_mode, options.retry_cancelled, now)?;
        total_affected.merge_from(&rep.affected);
        rep
    } else {
        RepairOutcome::default()
    };

    // 4. Download, independently verify, and atomically install pending binaries.
    let force_retry = options.force_retry_failed
        || matches!(trigger, ReconcileTrigger::Manual | ReconcileTrigger::Repair);
    let recheck_pending_placeholders =
        force_retry || trigger == ReconcileTrigger::RemoteNotification;
    let mut downloads = process_download_queue(
        db,
        token,
        runtime_mode,
        provider,
        observed_account,
        force_retry,
        recheck_pending_placeholders,
        now,
        abort_flag,
        hook.as_deref_mut(),
    )?;
    total_affected.merge_from(&downloads.affected);
    check_not_aborted(abort_flag)?;

    let library_prefix = ObjectKey::library_prefix(&token.destination.library_id);

    // 4b. Check for sibling libraries BEFORE any outbound publication or
    //     pruning. Carry any sibling IDs already discovered by the caller in
    //     this same attempt so a changing listing cannot publish or prune after
    //     an upstream baseline write was skipped.
    let mut pre_siblings = match discover_unexpected_siblings(provider, &token.destination.library_id) {
        Ok(sibs) => sibs,
        Err(err) => {
            let rec_err = ReconcileError::Provider(err);
            let _ = record_reconcile_attempt_error(
                db,
                token,
                runtime_mode,
                abort_flag,
                trigger,
                mcp_snapshot.as_ref(),
                &rec_err.to_string(),
                now,
            );
            return Err(rec_err);
        }
    };
    if !known_siblings.is_empty() {
        for sib in known_siblings {
            if *sib != token.destination.library_id {
                pre_siblings.push(sib.clone());
            }
        }
        pre_siblings.sort();
        pre_siblings.dedup();
    }

    // 4c. Fail closed if a previously established bound library vanished from
    //     remote storage (zero visible manifests — including when only a
    //     leftover placeholder or incomplete discovery remains): never publish
    //     into or prune a missing/uncertain destination and never advance
    //     `last_verified_sync_at`.
    if pre_siblings.is_empty() {
        if let Some(missing_err) = check_confirmed_library_still_present(
            db,
            token,
            provider,
            &library_prefix,
            receive.remote_manifests_seen,
        )? {
            let rec_err = ReconcileError::Provider(missing_err);
            let _ = record_reconcile_attempt_error(
                db,
                token,
                runtime_mode,
                abort_flag,
                trigger,
                mcp_snapshot.as_ref(),
                &rec_err.to_string(),
                now,
            );
            return Err(rec_err);
        }
    }

    // 5. Publish any local edits (desktop, standalone MCP, Keep choices,
    //    conflict resolutions, or fork-rotated edits). Route remote checks and
    //    any mid-publish GenerationConflict recovery through the exact same
    //    atomic receive+projection+download-queue transaction so late racing
    //    forks or prior-writer advances never commit unprojected, while
    //    guarding unsafe publication if any peer manifest is transiently
    //    unreadable, unexpected siblings appear, the previously confirmed
    //    remote library vanished, OR container discovery was incomplete.
    let mut late_siblings: Vec<LibraryId> = Vec::new();
    let mut late_missing_library: Option<ProviderError> = None;
    let publish = if !pre_siblings.is_empty() {
        PublishCycleOutcome::PausedAmbiguousSiblings {
            remote_check: receive.remote_check.clone(),
        }
    } else {
        match publish_cycle_with_remote_check_and_abort(
            db,
            token,
            runtime_mode,
            provider,
            abort_flag,
            |db, token, runtime_mode, provider| {
                let late_rec = receive_remote_updates(
                    db,
                    token,
                    runtime_mode,
                    provider,
                    observed_account,
                    now,
                    abort_flag,
                    None,
                )?;
                total_affected.merge_from(&late_rec.affected);
                if late_rec.queued_downloads > 0 {
                    let late_dl = process_download_queue(
                        db,
                        token,
                        runtime_mode,
                        provider,
                        observed_account,
                        force_retry,
                        recheck_pending_placeholders,
                        now,
                        abort_flag,
                        hook.as_deref_mut(),
                    )?;
                    total_affected.merge_from(&late_dl.affected);
                    downloads.merge_from(&late_dl);
                }
                let sibling_guard_err =
                    match discover_unexpected_siblings(provider, &token.destination.library_id) {
                        Ok(sibs) if !sibs.is_empty() => {
                            let count = sibs.len();
                            late_siblings = sibs;
                            Some(ProviderError::Transient {
                                key: Box::new(ObjectKey::blob(
                                    token.destination.library_id.clone(),
                                    Sha256Digest::from_bytes(&[]),
                                )),
                                reason: format!(
                                    "ambiguous_sibling_libraries: {count} unexpected sibling library(ies) detected; outbound writes paused"
                                ),
                            })
                        }
                        Ok(_) => None,
                        Err(err) => Some(err),
                    };
                let missing_guard_err = if sibling_guard_err.is_none() {
                    let err_opt = check_confirmed_library_still_present(
                        db,
                        token,
                        provider,
                        &library_prefix,
                        late_rec.remote_manifests_seen,
                    )?;
                    if let Some(ref err) = err_opt {
                        late_missing_library = Some(err.clone());
                    }
                    err_opt
                } else {
                    None
                };
                let publish_guard_err = late_rec
                    .transient_peer_manifest_errors
                    .first()
                    .map(|(key, reason)| ProviderError::Transient {
                        key: Box::new(key.clone()),
                        reason: format!(
                            "peer manifest {key} transiently unreadable ({reason}); refusing unsafe publication"
                        ),
                    })
                    .or(sibling_guard_err)
                    .or(missing_guard_err)
                    .or_else(|| {
                        provider
                            .unresolved_discovery_reason(&library_prefix)
                            .map(|reason| ProviderError::Transient {
                                key: Box::new(ObjectKey::blob(
                                    token.destination.library_id.clone(),
                                    Sha256Digest::from_bytes(&[]),
                                )),
                                reason: format!(
                                    "incomplete_discovery ({reason}); refusing unsafe publication"
                                ),
                            })
                    });
                Ok((late_rec.remote_check, publish_guard_err))
            },
        ) {
            Ok(res) => res,
            Err(ReconcileError::Publish(DurablePublishError::Provider(ref perr)))
                if !late_siblings.is_empty()
                    || perr.to_string().contains("ambiguous_sibling_libraries") =>
            {
                if late_siblings.is_empty() {
                    if let Ok(sibs) =
                        discover_unexpected_siblings(provider, &token.destination.library_id)
                    {
                        late_siblings = sibs;
                    }
                }
                PublishCycleOutcome::PausedAmbiguousSiblings {
                    remote_check: receive.remote_check.clone(),
                }
            }
            Err(err) => {
                let err = match err {
                    ReconcileError::Publish(DurablePublishError::RemoteFormatUnsupported {
                        object_key,
                        detail,
                    }) => ReconcileError::RemoteFormatUnsupported { object_key, detail },
                    other => other,
                };
                let _ = record_reconcile_attempt_error(
                    db,
                    token,
                    runtime_mode,
                    abort_flag,
                    trigger,
                    mcp_snapshot.as_ref(),
                    &err.to_string(),
                    now,
                );
                return Err(err);
            }
        }
    };

    if pre_siblings.is_empty() && late_siblings.is_empty() {
        if let Some(missing_err) = late_missing_library {
            let rec_err = ReconcileError::Provider(missing_err);
            let _ = record_reconcile_attempt_error(
                db,
                token,
                runtime_mode,
                abort_flag,
                trigger,
                mcp_snapshot.as_ref(),
                &rec_err.to_string(),
                now,
            );
            return Err(rec_err);
        }
        if provider
            .unresolved_discovery_reason(&library_prefix)
            .is_some_and(|r| r.contains("remote_library_missing"))
        {
            let rec_err = ReconcileError::Provider(ProviderError::Transient {
                key: Box::new(ObjectKey::blob(
                    token.destination.library_id.clone(),
                    Sha256Digest::from_bytes(&[]),
                )),
                reason: "remote_library_missing".to_string(),
            });
            let _ = record_reconcile_attempt_error(
                db,
                token,
                runtime_mode,
                abort_flag,
                trigger,
                mcp_snapshot.as_ref(),
                &rec_err.to_string(),
                now,
            );
            return Err(rec_err);
        }
    }

    check_not_aborted(abort_flag)?;

    // 6. Discover sibling libraries across the container BEFORE any pruning so
    //    pruning never runs while any unexpected sibling exists (including after
    //    simultaneous creations), and check for unresolved remote placeholders
    //    or incomplete discovery. Never auto-join or claim success across
    //    siblings or incomplete listings.
    let mut sibling_libraries = if !pre_siblings.is_empty() {
        pre_siblings
    } else if !late_siblings.is_empty() {
        late_siblings
    } else {
        discover_unexpected_siblings(provider, &token.destination.library_id)?
    };
    let publish = if !sibling_libraries.is_empty()
        && matches!(publish, PublishCycleOutcome::NeedsRetry { .. })
    {
        PublishCycleOutcome::PausedAmbiguousSiblings {
            remote_check: receive.remote_check.clone(),
        }
    } else {
        publish
    };

    let pre_prune_unresolved_placeholders = provider.has_unresolved_placeholders(&library_prefix);
    let pre_prune_unresolved_discovery = provider.unresolved_discovery_reason(&library_prefix);

    // 6b. Safely prune ONLY the local writer's older confirmed manifests and
    //     unreachable metadata chunks after a new confirmation (retaining
    //     latest 3 confirmed generations + staged work; skipping under any
    //     sibling ambiguity or discovery uncertainty).
    let (prune, prune_detected_sibling, prune_detected_missing) = if !sibling_libraries.is_empty() {
        (
            PruneOutcome::SkippedUnsafe {
                reason: format!(
                    "ambiguous_sibling_libraries: {} unexpected sibling library(ies) detected",
                    sibling_libraries.len()
                ),
            },
            false,
            false,
        )
    } else if let Some(ref reason) = pre_prune_unresolved_discovery {
        (
            PruneOutcome::SkippedUnsafe {
                reason: format!("incomplete_discovery: {reason}"),
            },
            false,
            false,
        )
    } else {
        let exec = prune::prune_local_writer_history_detailed(
            db,
            token,
            runtime_mode,
            provider,
            now,
            None,
        )?;
        (
            exec.outcome,
            exec.detected_sibling,
            exec.detected_missing_library,
        )
    };

    // Re-read provider discovery/placeholder flags AFTER pruning so any
    // incomplete listing, mid-prune sibling detection, vanished target, or
    // newly encountered placeholder recorded during `prune_local_writer_history`
    // propagates cleanly into `sibling_libraries`, prevents `verified_complete`
    // and `last_verified_sync_at` from advancing, and surfaces `paused_siblings`
    // or `remote_library_missing` on the worker!
    let post_prune_discovery = provider.unresolved_discovery_reason(&library_prefix);
    let mid_prune_sibling = prune_detected_sibling
        || post_prune_discovery
            .as_deref()
            .is_some_and(|r| r.contains("ambiguous_sibling_libraries"));
    if sibling_libraries.is_empty() && mid_prune_sibling {
        sibling_libraries = discover_unexpected_siblings(provider, &token.destination.library_id)?;
    }
    let mid_prune_missing = prune_detected_missing
        || post_prune_discovery
            .as_deref()
            .is_some_and(|r| r.contains("remote_library_missing"));
    if sibling_libraries.is_empty() && mid_prune_missing {
        let rec_err = ReconcileError::Provider(ProviderError::Transient {
            key: Box::new(ObjectKey::blob(
                token.destination.library_id.clone(),
                Sha256Digest::from_bytes(&[]),
            )),
            reason: "remote_library_missing".to_string(),
        });
        let _ = record_reconcile_attempt_error(
            db,
            token,
            runtime_mode,
            abort_flag,
            trigger,
            mcp_snapshot.as_ref(),
            &rec_err.to_string(),
            now,
        );
        return Err(rec_err);
    }

    let has_unresolved_placeholders =
        pre_prune_unresolved_placeholders || provider.has_unresolved_placeholders(&library_prefix);
    let unresolved_discovery_reason = pre_prune_unresolved_discovery
        .or(post_prune_discovery)
        .or_else(|| {
            (mid_prune_sibling && sibling_libraries.is_empty())
                .then(|| "ambiguous_sibling_libraries".to_string())
        });

    // 7. Advance `last_verified_sync_at` ONLY when ALL known required work is
    //    verified complete (zero incomplete writers, zero remaining download
    //    queue entries, zero staged generations, zero dirty revisions, zero
    //    unresolved remote placeholders, zero incomplete discovery issues,
    //    zero unexpected sibling libraries, and confirmed or up-to-date
    //    publication).
    let (verified_complete, last_verified_sync_at) = finalize_reconcile_state_in_tx(
        db,
        token,
        runtime_mode,
        abort_flag,
        trigger,
        &publish,
        mcp_snapshot.as_ref(),
        &sibling_libraries,
        has_unresolved_placeholders,
        unresolved_discovery_reason.as_deref(),
        now,
    )?;

    Ok(ReconcileReport {
        trigger,
        mcp_notify_recovered,
        receive,
        repair,
        downloads,
        publish,
        prune,
        affected: total_affected,
        sibling_libraries,
        has_unresolved_placeholders,
        unresolved_discovery_reason,
        verified_complete,
        last_verified_sync_at,
    })
}

fn discover_unexpected_siblings<P: SyncObjectProvider>(
    provider: &P,
    bound_library_id: &LibraryId,
) -> ProviderResult<Vec<LibraryId>> {
    let mut siblings = provider.discover_sibling_libraries()?;
    siblings.retain(|id| id != bound_library_id);
    siblings.sort();
    siblings.dedup();
    Ok(siblings)
}

fn check_confirmed_library_still_present<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    provider: &P,
    library_prefix: &str,
    remote_manifests_seen: usize,
) -> ReconcileResult<Option<ProviderError>> {
    if remote_manifests_seen > 0 {
        return Ok(None);
    }
    if !has_confirmed_remote_history_on(&db.reader(), &token.destination)? {
        return Ok(None);
    }
    let reason = if let Some(disc_reason) = provider.unresolved_discovery_reason(library_prefix) {
        format!("incomplete_discovery ({disc_reason}); zero visible manifests for confirmed library")
    } else if provider.has_unresolved_placeholders(library_prefix) {
        "remote_library_missing: zero visible manifests with leftover placeholder under confirmed library"
            .to_string()
    } else {
        "remote_library_missing".to_string()
    };
    Ok(Some(ProviderError::Transient {
        key: Box::new(ObjectKey::blob(
            token.destination.library_id.clone(),
            Sha256Digest::from_bytes(&[]),
        )),
        reason,
    }))
}

fn has_confirmed_remote_history_on(
    conn: &Connection,
    dest: &DestinationKey,
) -> ReconcileResult<bool> {
    let confirmed: bool = conn.query_row(
        "SELECT
            EXISTS(
                SELECT 1 FROM sync_destination_writers
                WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                  AND last_confirmed_generation > 0
            )
            OR EXISTS(
                SELECT 1 FROM sync_writer_manifest_receipts
                WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                  AND receipt_kind IN ('self_confirmed', 'remote_merged')
            )
            OR EXISTS(
                SELECT 1 FROM sync_known_remote_blobs
                WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
            )
            OR EXISTS(
                SELECT 1 FROM sync_writer_receive_state
                WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                  AND (last_applied_generation > 0 OR highest_seen_generation > 0)
            )",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| r.get(0),
    )?;
    if confirmed {
        return Ok(true);
    }
    let has_recovery_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_recovery_runs')",
        [],
        |r| r.get(0),
    )?;
    if !has_recovery_table {
        return Ok(false);
    }
    let confirmed_recovery: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_recovery_runs
            WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
              AND (
                  (scenario = 'join_existing_v2' AND phase IN ('db_committed', 'publishing', 'completed', 'cancelled'))
                  OR (scenario = 'legacy_migrate_to_v2' AND phase = 'completed' AND baseline_id IS NOT NULL)
              )
        )",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| r.get(0),
    )?;
    Ok(confirmed_recovery)
}

/// Standard testable reconciliation entry point for launch, resume,
/// notifications (including `.mcp-notify`), periodic checks, manual sync, and
/// repair.
pub fn reconcile<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    trigger: ReconcileTrigger,
    options: &ReconcileOptions,
) -> ReconcileResult<ReconcileReport> {
    reconcile_with_hooks(db, token, runtime_mode, provider, trigger, options, None)
}

/// Process an asynchronous remote-change notification callback, failing closed
/// with `ReconcileError::StaleCallback` if the observed account, destination,
/// or binding epoch no longer matches the active destination binding.
pub fn deliver_remote_notification<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    observed_account_id: &str,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    options: &ReconcileOptions,
) -> ReconcileResult<ReconcileReport> {
    if observed_account_id != token.destination.account_id {
        return Err(ReconcileError::StaleCallback {
            reason: format!(
                "notification account {:?} does not match bound account {:?}",
                observed_account_id, token.destination.account_id
            ),
        });
    }
    {
        let conn = db.reader();
        ensure_reconcile_schema_ready_on(&conn)?;
        verify_active_binding_on(&conn, token, runtime_mode).map_err(|e| match e {
            DurablePublishError::StaleBinding { reason } => {
                ReconcileError::StaleCallback { reason }
            }
            DurablePublishError::DestinationPaused { status, reason } => {
                ReconcileError::StaleCallback {
                    reason: format!("destination paused ({status:?}): {reason}"),
                }
            }
            other => ReconcileError::Publish(other),
        })?;
    }

    let mut effective_opts = options.clone();
    effective_opts.observed_account_id = Some(observed_account_id.to_string());
    reconcile(
        db,
        token,
        runtime_mode,
        provider,
        ReconcileTrigger::RemoteNotification,
        &effective_opts,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_reconcile_state_in_tx(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    abort_flag: Option<&AtomicBool>,
    trigger: ReconcileTrigger,
    publish: &PublishCycleOutcome,
    mcp_snapshot: Option<&McpNotifySnapshot>,
    sibling_libraries: &[LibraryId],
    has_unresolved_placeholders: bool,
    unresolved_discovery_reason: Option<&str>,
    now: i64,
) -> ReconcileResult<(bool, Option<i64>)> {
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    check_not_aborted(abort_flag)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;

    let incomplete_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sync_writer_receive_state
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
           AND pending_incomplete_generation IS NOT NULL",
        params![
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
        ],
        |r| r.get(0),
    )?;

    let remaining_downloads: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sync_download_queue
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
        ],
        |r| r.get(0),
    )?;

    let has_staged = load_staged_generation_summary_on(&tx, &token.destination)?.is_some();
    let has_dirty = !list_dirty_revisions_on(&tx)?.is_empty();
    let publish_settled = matches!(
        publish,
        PublishCycleOutcome::UpToDate { .. } | PublishCycleOutcome::Confirmed { .. }
    );

    let verified_complete = incomplete_count == 0
        && remaining_downloads == 0
        && !has_staged
        && !has_dirty
        && publish_settled
        && sibling_libraries.is_empty()
        && !has_unresolved_placeholders
        && unresolved_discovery_reason.is_none();

    let prev_verified: Option<i64> = tx
        .query_row(
            "SELECT last_verified_sync_at FROM sync_reconcile_state
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| r.get(0),
        )
        .optional()?
        .flatten();

    let next_verified = if verified_complete {
        Some(now)
    } else {
        prev_verified
    };

    let last_error: Option<String> = if verified_complete {
        None
    } else if !sibling_libraries.is_empty() {
        Some(format!(
            "unexpected sibling library count ({}) detected under v2/libraries; explicit join required",
            sibling_libraries.len()
        ))
    } else if let Some(reason) = unresolved_discovery_reason {
        Some(format!("incomplete_discovery: {reason}"))
    } else if has_unresolved_placeholders {
        Some("remote placeholder or delayed objects remain unresolved".to_string())
    } else if incomplete_count > 0 {
        Some(format!("{incomplete_count} writer(s) have incomplete newer generations"))
    } else if remaining_downloads > 0 {
        Some(format!("{remaining_downloads} binary download(s) remain incomplete"))
    } else if has_staged || !publish_settled {
        Some("staged publication awaiting remote confirmation".to_string())
    } else if has_dirty {
        Some("unpublished local edits remain pending".to_string())
    } else {
        None
    };

    let (mcp_mtime, mcp_len, mcp_digest) = match mcp_snapshot {
        Some(s) => (
            Some(s.mtime_ms),
            Some(s.byte_length as i64),
            Some(s.digest.as_prefixed_str()),
        ),
        None => (None, None, None),
    };

    tx.execute(
        "INSERT INTO sync_reconcile_state
           (provider, account_id, library_id, last_verified_sync_at, last_attempt_at,
            last_trigger, last_mcp_notify_mtime_ms, last_mcp_notify_len,
            last_mcp_notify_digest, last_pruned_generation, last_error, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11)
         ON CONFLICT(provider, account_id, library_id) DO UPDATE SET
           last_verified_sync_at = excluded.last_verified_sync_at,
           last_attempt_at = excluded.last_attempt_at,
           last_trigger = excluded.last_trigger,
           last_mcp_notify_mtime_ms = COALESCE(excluded.last_mcp_notify_mtime_ms, last_mcp_notify_mtime_ms),
           last_mcp_notify_len = COALESCE(excluded.last_mcp_notify_len, last_mcp_notify_len),
           last_mcp_notify_digest = COALESCE(excluded.last_mcp_notify_digest, last_mcp_notify_digest),
           last_error = excluded.last_error,
           updated_at = excluded.updated_at",
        params![
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            next_verified,
            now,
            trigger.as_str(),
            mcp_mtime,
            mcp_len,
            mcp_digest,
            last_error,
            now,
        ],
    )?;

    check_not_aborted(abort_flag)?;
    tx.commit()?;
    Ok((verified_complete, next_verified))
}

#[allow(clippy::too_many_arguments)]
fn record_reconcile_attempt_error(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    abort_flag: Option<&AtomicBool>,
    trigger: ReconcileTrigger,
    mcp_snapshot: Option<&McpNotifySnapshot>,
    err_msg: &str,
    now: i64,
) -> ReconcileResult<()> {
    if check_not_aborted(abort_flag).is_err() {
        return Ok(());
    }
    let dest = &token.destination;
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if ensure_reconcile_schema_ready_on(&tx).is_err() {
        return Ok(());
    }
    if check_not_aborted(abort_flag).is_err()
        || verify_active_binding_on(&tx, token, runtime_mode).is_err()
    {
        return Ok(());
    }
    let (mcp_mtime, mcp_len, mcp_digest) = match mcp_snapshot {
        Some(s) => (
            Some(s.mtime_ms),
            Some(s.byte_length as i64),
            Some(s.digest.as_prefixed_str()),
        ),
        None => (None, None, None),
    };
    tx.execute(
        "INSERT INTO sync_reconcile_state
           (provider, account_id, library_id, last_verified_sync_at, last_attempt_at,
            last_trigger, last_mcp_notify_mtime_ms, last_mcp_notify_len,
            last_mcp_notify_digest, last_pruned_generation, last_error, updated_at)
         VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10)
         ON CONFLICT(provider, account_id, library_id) DO UPDATE SET
           last_attempt_at = excluded.last_attempt_at,
           last_trigger = excluded.last_trigger,
           last_mcp_notify_mtime_ms = COALESCE(excluded.last_mcp_notify_mtime_ms, last_mcp_notify_mtime_ms),
           last_mcp_notify_len = COALESCE(excluded.last_mcp_notify_len, last_mcp_notify_len),
           last_mcp_notify_digest = COALESCE(excluded.last_mcp_notify_digest, last_mcp_notify_digest),
           last_error = excluded.last_error,
           updated_at = excluded.updated_at",
        params![
            dest.provider,
            dest.account_id,
            dest.library_id.as_str(),
            now,
            trigger.as_str(),
            mcp_mtime,
            mcp_len,
            mcp_digest,
            err_msg,
            now,
        ],
    )?;
    if check_not_aborted(abort_flag).is_err() {
        return Ok(());
    }
    tx.commit()?;
    Ok(())
}
