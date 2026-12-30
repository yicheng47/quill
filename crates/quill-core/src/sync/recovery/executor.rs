//! Staged recovery execution, verified local rollback copy, commit-time
//! recheck, atomic SQLite application, explicit publish boundary, cancellation,
//! and durable restart recovery (#370 M5a).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::Db;
use crate::error::AppError;
use crate::sync::capture::{domain_as_str, persist_replica_state_on};
use crate::sync::format::{
    check_blob_payload_allowed, LibraryId, ObjectKey, ProtectionMode, Sha256Digest,
};
use crate::sync::identity::{
    ensure_or_rotate_identity, load_local_state_opt_on, rotate_writer_identity, CaptureState,
};
use crate::sync::merge::{ContentRef, ReplicaProjection, SyncDomain};
use crate::sync::publish::{
    check_remote_compatibility_and_forks, compute_state_fingerprint,
    is_exact_staged_manifest_in_flight, load_destination, load_staged_generation_summary,
    publish_cycle_with_remote_check_and_abort, reconstruct_library_view_with_mode,
    validate_protection_mode_for_runtime, BindingToken, ConfirmationStatus, DestinationKey,
    DurablePublishError, ObjectMeta, ProviderError, PublishCycleOutcome, PublicationRuntimeMode,
    PutOutcome, ReconstructError, SyncObjectProvider,
};
use crate::sync::reconcile::{
    apply_projection_in_tx, canonical_rel_path_key, is_safe_book_rel_path, reconcile,
    reconcile_with_known_siblings, ReconcileOptions, ReconcileReport, ReconcileTrigger,
};

use super::baseline::{
    decode_migration_baseline, discover_and_verify_remote_baselines,
    persist_migration_baseline_in_tx, BaselineOriginKind, EncodedMigrationBaseline,
    RemoteBaselineDiscovery,
};
use super::inventory::{
    compute_local_db_fingerprint_on, compute_non_sync_db_fingerprint_on,
    compute_rollback_guard_db_fingerprint_on, ensure_no_symlink_components_under,
    inventory_legacy_source, inventory_local_library, validate_active_library_paths,
    verify_readable_book_bytes, verify_readable_cover_bytes,
};
use super::legacy_source::{LegacySource, SourceCopyOutcome, SourceReadOutcome};
use super::planner::{
    apply_classified_local_edits_to_state, check_destination_isolation_on,
    preview_recovery_with_account_switch, ConflictDecisionChoice, ConflictKind, PlannedAssetCopy,
    PreviewRequest, RecoveryBlocker, RecoveryPreview, RecoveryScenario,
};
use super::{
    ensure_recovery_schema_ready_on, RecoveryError, RecoveryResult, RecoveryRunPhase,
    RECOVERY_RUNS_REL_DIR,
};

const ROLLBACK_SPACE_MARGIN_BYTES: u64 = 1024 * 1024;
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// Cooperative cancellation token checked across every staging, rollback,
/// recheck, apply, and publish step.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn check(&self, stage: &str) -> RecoveryResult<()> {
        if self.is_cancelled() {
            Err(RecoveryError::Cancelled {
                reason: format!("cancelled before/during {stage}"),
            })
        } else {
            Ok(())
        }
    }
}

/// Injectable disk-space provider so low-space handling is tested
/// deterministically without filling real storage.
pub trait AvailableSpaceProvider {
    fn available_bytes(&self, path: &Path) -> RecoveryResult<u64>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultSpaceProvider;

impl AvailableSpaceProvider for DefaultSpaceProvider {
    fn available_bytes(&self, path: &Path) -> RecoveryResult<u64> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;

            let probe = if path.exists() {
                path
            } else {
                path.parent().unwrap_or(path)
            };
            let c_path = CString::new(probe.as_os_str().as_bytes())
                .map_err(|_| RecoveryError::CorruptState("path contains NUL".into()))?;
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: `c_path` is NUL-terminated and `stat` is a valid mutable `statvfs`.
            let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
            if rc != 0 {
                return Err(RecoveryError::Io(std::io::Error::last_os_error()));
            }
            let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            Ok(avail)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;

            #[link(name = "kernel32")]
            extern "system" {
                fn GetDiskFreeSpaceExW(
                    lp_directory_name: *const u16,
                    lp_free_bytes_available_to_caller: *mut u64,
                    lp_total_number_of_bytes: *mut u64,
                    lp_total_number_of_free_bytes: *mut u64,
                ) -> i32;
            }

            let probe = if path.exists() {
                path
            } else {
                path.parent().unwrap_or(path)
            };
            let wide: Vec<u16> = probe
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut free_avail = 0u64;
            let mut total_bytes = 0u64;
            let mut total_free = 0u64;
            // SAFETY: `wide` is NUL-terminated UTF-16 and all out pointers are valid mutable `u64`s.
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut free_avail,
                    &mut total_bytes,
                    &mut total_free,
                )
            };
            if ok == 0 {
                return Err(RecoveryError::Io(std::io::Error::last_os_error()));
            }
            Ok(free_avail)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(RecoveryError::CorruptState(
                "available disk space probe unsupported on this platform".to_string(),
            ))
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FixedSpaceProvider {
    pub available_bytes: u64,
}

impl AvailableSpaceProvider for FixedSpaceProvider {
    fn available_bytes(&self, _path: &Path) -> RecoveryResult<u64> {
        Ok(self.available_bytes)
    }
}

/// Deterministic crash/interruption boundaries across file and SQLite staging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryBoundary {
    AfterStaging,
    AfterRollbackVerified,
    AfterFileInstallBeforeDbCommit,
    AfterDbCommitBeforeJournalUpdate,
    AfterDbCommitBeforePublish,
    AfterPublishBeforeFinalize,
}

/// Live provider account-identity observer polled freshly at commit-entry,
/// pre-commit recheck, pre-DB-commit, and pre-publish boundaries so an account
/// switch or sign-out mid-recovery is detected immediately without trusting a
/// frozen request string.
pub trait AccountIdentityObserver {
    fn current_account_id(&self, provider: &str) -> RecoveryResult<Option<String>>;
}

#[derive(Debug, Clone)]
pub struct StaticAccountObserver(pub Option<String>);

impl AccountIdentityObserver for StaticAccountObserver {
    fn current_account_id(&self, _provider: &str) -> RecoveryResult<Option<String>> {
        Ok(self.0.clone())
    }
}

#[derive(Debug, Clone, Default)]
pub struct SharedAccountObserver(Arc<Mutex<Option<String>>>);

impl SharedAccountObserver {
    pub fn new(account_id: Option<String>) -> Self {
        Self(Arc::new(Mutex::new(account_id)))
    }

    pub fn set(&self, account_id: Option<String>) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = account_id;
        }
    }
}

impl AccountIdentityObserver for SharedAccountObserver {
    fn current_account_id(&self, _provider: &str) -> RecoveryResult<Option<String>> {
        let guard = self
            .0
            .lock()
            .map_err(|_| RecoveryError::CorruptState("account observer mutex poisoned".into()))?;
        Ok(guard.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackBoundary {
    BeforeDbRestore,
    AfterDbRestoreBeforeFileRestore,
}

pub type RecoveryBoundaryHook<'a> = dyn FnMut(RecoveryBoundary, &str) -> Result<(), String> + 'a;
pub type RollbackBoundaryHook<'a> = dyn FnMut(RollbackBoundary, &str) -> Result<(), String> + 'a;
pub type CopyFailureHook<'a> = dyn FnMut(&str) -> Result<(), String> + 'a;

/// One run-owned book file installed into `books/` during this recovery run,
/// journaled BEFORE installation so pre-commit or explicit rollback removes
/// ONLY verified run-owned files and never erases concurrent MCP additions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedInstalledFile {
    pub rel_path: String,
    pub byte_length: u64,
    pub digest: String,
}

/// Explicit caller confirmation required before any staging, local mutation,
/// binding, or simulated provider write may occur.
#[derive(Debug, Clone)]
pub struct RecoveryConfirmation {
    pub request: PreviewRequest,
    pub expected_preview_fingerprint: Sha256Digest,
    pub decisions: BTreeMap<String, ConflictDecisionChoice>,
    /// Must be `false` for `LegacyLocalCopyBack` and `true` for v2 sync
    /// destinations to authorize new-format remote writes.
    pub publish_approved: bool,
    pub now_ms: Option<i64>,
}

/// One file recorded in a verified rollback manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackFileEntry {
    /// Target path relative to `db.data_dir` (e.g. `books/b1.epub`, `device.json`).
    pub target_rel_path: String,
    /// Backup copy path relative to the rollback directory.
    pub backup_rel_path: String,
    pub byte_length: u64,
    pub digest: String,
}

/// Verified rollback snapshot manifest persisted at
/// `.sync-recovery/runs/<run-id>/rollback/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackManifest {
    pub run_id: String,
    pub created_at: i64,
    pub db_backup_rel_path: String,
    pub db_byte_length: u64,
    pub db_digest: String,
    pub files: Vec<RollbackFileEntry>,
    pub pre_existing_book_paths: Vec<String>,
    pub had_device_json: bool,
    pub had_install_token: bool,
    pub had_icloud_setting: bool,
}

/// Durable on-disk journal mirroring `sync_recovery_runs` so restarts recover
/// cleanly even across crashes before SQLite commit or after SQLite rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryJournal {
    pub run_id: String,
    pub scenario: RecoveryScenario,
    pub phase: RecoveryRunPhase,
    pub provider: Option<String>,
    pub account_id: Option<String>,
    pub library_id: Option<String>,
    pub protection_mode: String,
    pub baseline_id: Option<String>,
    pub baseline_object_key: Option<String>,
    pub will_publish_new_baseline: bool,
    #[serde(default)]
    pub expected_remote_writers_at_preview: Option<bool>,
    #[serde(default)]
    pub explicit_baseline_selected: bool,
    pub preview_fingerprint: String,
    pub publish_approved: bool,
    #[serde(default)]
    pub approved_binding_epoch: Option<u64>,
    #[serde(default)]
    pub post_commit_db_fingerprint: Option<String>,
    #[serde(default)]
    pub post_commit_files_fingerprint: Option<String>,
    #[serde(default)]
    pub rollback_db_restored: bool,
    #[serde(default)]
    pub rollback_writer_rotated: bool,
    #[serde(default)]
    pub remote_publish_attempted: bool,
    pub rollback_rel_dir: Option<String>,
    pub rollback_manifest_sha: Option<String>,
    pub installed_book_paths: Vec<String>,
    #[serde(default)]
    pub owned_installed_files: Vec<OwnedInstalledFile>,
    #[serde(default)]
    pub planned_deleted_book_paths: Vec<String>,
    #[serde(default)]
    pub owned_deleted_book_paths: Vec<String>,
    #[serde(default)]
    pub cancel_dest_status: Option<String>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Persisted row snapshot from `sync_recovery_runs` (migration 018).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryRunRecord {
    pub run_id: String,
    pub scenario: RecoveryScenario,
    pub phase: RecoveryRunPhase,
    pub provider: Option<String>,
    pub account_id: Option<String>,
    pub library_id: Option<String>,
    pub baseline_id: Option<String>,
    pub preview_fingerprint: Sha256Digest,
    pub publish_approved: bool,
    pub rollback_rel_dir: Option<String>,
    pub rollback_manifest_sha: Option<Sha256Digest>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Result of a committed recovery or migration run.
#[derive(Debug, Clone)]
pub struct CommitRecoveryReport {
    pub run_id: String,
    pub scenario: RecoveryScenario,
    pub phase: RecoveryRunPhase,
    pub rollback_rel_dir: String,
    pub rollback_manifest_sha: Sha256Digest,
    pub baseline_id: Option<Sha256Digest>,
    pub baseline_object_key: Option<ObjectKey>,
    pub baseline_put_outcome: Option<PutOutcome>,
    pub binding_token: Option<BindingToken>,
    pub publish_outcome: Option<PublishCycleOutcome>,
    pub reconcile_report: Option<ReconcileReport>,
    pub books_staged_locally: usize,
    pub covers_staged_locally: usize,
    pub awaiting_remote_confirmation: bool,
}

/// Result of resuming an interrupted recovery run on restart.
#[derive(Debug, Clone)]
pub struct ResumeRecoveryReport {
    pub run_id: String,
    pub previous_phase: RecoveryRunPhase,
    pub final_phase: RecoveryRunPhase,
    pub restored_from_rollback: bool,
    pub baseline_confirmed: bool,
    pub publish_outcome: Option<PublishCycleOutcome>,
    pub reconcile_report: Option<ReconcileReport>,
}

/// Result of executing a verified local rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub run_id: String,
    pub restored_db_digest: Sha256Digest,
    pub restored_file_count: usize,
    pub removed_new_file_count: usize,
}

#[derive(Debug)]
struct StagedBookArtifact {
    book_id: String,
    staged_abs_path: PathBuf,
    target_rel_path: String,
    content_ref: ContentRef,
}

#[derive(Debug)]
struct StagedCoverArtifact {
    book_id: String,
    bytes: Vec<u8>,
}

/// Stage, validate, build a verified local rollback copy, recheck freshness and
/// identity, commit atomically to SQLite, and (only when explicitly approved for
/// a simulated v2 destination) publish to the provider.
#[allow(clippy::too_many_arguments)]
pub fn commit_recovery<P: SyncObjectProvider>(
    db: &Db,
    confirmation: &RecoveryConfirmation,
    legacy_source: Option<&dyn LegacySource>,
    provider: Option<&mut P>,
    account_observer: Option<&dyn AccountIdentityObserver>,
    cancel: &CancellationToken,
    space_provider: &dyn AvailableSpaceProvider,
    boundary_hook: Option<&mut RecoveryBoundaryHook<'_>>,
    copy_failure_hook: Option<&mut CopyFailureHook<'_>>,
) -> RecoveryResult<CommitRecoveryReport> {
    commit_recovery_with_account_switch(
        db,
        confirmation,
        legacy_source,
        provider,
        account_observer,
        cancel,
        space_provider,
        boundary_hook,
        copy_failure_hook,
        None,
    )
}

/// Like [`commit_recovery`], allowing an explicitly user-confirmed switch away
/// from a specific `paused_account_mismatch` destination (still failing closed
/// if any other destination is active or holds an unresolved staged generation).
#[allow(clippy::too_many_arguments)]
pub fn commit_recovery_with_account_switch<P: SyncObjectProvider>(
    db: &Db,
    confirmation: &RecoveryConfirmation,
    legacy_source: Option<&dyn LegacySource>,
    provider: Option<&mut P>,
    account_observer: Option<&dyn AccountIdentityObserver>,
    cancel: &CancellationToken,
    space_provider: &dyn AvailableSpaceProvider,
    mut boundary_hook: Option<&mut RecoveryBoundaryHook<'_>>,
    mut copy_failure_hook: Option<&mut CopyFailureHook<'_>>,
    allow_account_switch_from: Option<&DestinationKey>,
) -> RecoveryResult<CommitRecoveryReport> {
    let now = confirmation
        .now_ms
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());

    // 0. Refuse symlinked active library roots / books / covers / recovery dirs
    //    before staging, copying, committing, or unlinking anything.
    validate_active_library_paths(&db.data_dir)?;

    // 1. Validate explicit publish, protection-mode, and LIVE account-identity
    //    authorization upfront.
    if confirmation.request.scenario.is_local_only() {
        if confirmation.publish_approved {
            return Err(RecoveryError::PublishForbiddenForLocalOnly);
        }
        if provider.is_some() || confirmation.request.destination.is_some() {
            return Err(RecoveryError::PublishForbiddenForLocalOnly);
        }
    } else {
        validate_protection_mode_for_runtime(
            confirmation.request.protection_mode,
            confirmation.request.runtime_mode,
        )?;
        if !confirmation.publish_approved {
            return Err(RecoveryError::PublishNotApproved);
        }
        let Some(ref dest) = confirmation.request.destination else {
            return Err(RecoveryError::CorruptState(
                "v2 confirmation requires destination".to_string(),
            ));
        };
        verify_live_account_matches(dest, confirmation.request.observed_account_id.as_deref(), account_observer)?;
        let Some(prov) = provider.as_deref() else {
            return Err(RecoveryError::CorruptState(
                "v2 confirmation requires provider".to_string(),
            ));
        };
        prov.validate_runtime_and_protection_mode(
            confirmation.request.protection_mode,
            confirmation.request.runtime_mode,
        )?;
    }

    cancel.check("commit_entry")?;

    // 2. Recompute preview read-only and verify preview freshness, blockers,
    //    and explicit conflict decisions BEFORE touching disk or SQLite.
    let fresh_preview = preview_recovery_with_account_switch(
        db,
        &confirmation.request,
        legacy_source,
        provider.as_deref(),
        allow_account_switch_from,
    )?;
    if fresh_preview.preview_fingerprint != confirmation.expected_preview_fingerprint {
        return Err(RecoveryError::StalePreview {
            reason: "local library, legacy source, or remote state changed since preview"
                .to_string(),
        });
    }
    if !fresh_preview.can_commit {
        if let Some(RecoveryBlocker::CrossDestinationHistoryConflict { reason, .. }) =
            fresh_preview
                .blockers
                .iter()
                .find(|b| matches!(b, RecoveryBlocker::CrossDestinationHistoryConflict { .. }))
        {
            return Err(RecoveryError::CrossDestinationHistoryConflict {
                reason: reason.clone(),
            });
        }
        let reasons: Vec<String> = fresh_preview
            .blockers
            .iter()
            .map(|b| format!("{b:?}"))
            .chain(fresh_preview.unresolved.iter().map(|u| format!("{u:?}")))
            .collect();
        return Err(RecoveryError::Blocked { reasons });
    }
    validate_conflict_decisions(&fresh_preview, &confirmation.decisions)?;

    let run_id = format!("rec-{}", Uuid::new_v4());
    let run_rel_dir = format!("{RECOVERY_RUNS_REL_DIR}/{run_id}");
    let run_abs_dir = db.data_dir.join(&run_rel_dir);
    let staged_dir = run_abs_dir.join("staged");
    let rollback_rel_dir = format!("{run_rel_dir}/rollback");
    let rollback_abs_dir = db.data_dir.join(&rollback_rel_dir);

    // 3. Space check BEFORE staging or rollback creation.
    let estimated_needed = estimate_required_space_bytes(db, &fresh_preview)?;
    let available = space_provider.available_bytes(&db.data_dir)?;
    if available < estimated_needed {
        return Err(RecoveryError::InsufficientSpace {
            required_bytes: estimated_needed,
            available_bytes: available,
        });
    }

    fs::create_dir_all(&staged_dir)?;

    let mut journal = RecoveryJournal {
        run_id: run_id.clone(),
        scenario: confirmation.request.scenario,
        phase: RecoveryRunPhase::Staging,
        provider: confirmation
            .request
            .destination
            .as_ref()
            .map(|d| d.provider.clone()),
        account_id: confirmation
            .request
            .destination
            .as_ref()
            .map(|d| d.account_id.clone()),
        library_id: confirmation
            .request
            .destination
            .as_ref()
            .map(|d| d.library_id.as_str().to_string()),
        protection_mode: confirmation.request.protection_mode.as_str().to_string(),
        baseline_id: fresh_preview
            .established_or_joined_baseline_id
            .as_ref()
            .map(Sha256Digest::as_prefixed_str),
        baseline_object_key: fresh_preview
            .encoded_baseline
            .as_ref()
            .filter(|_| !confirmation.request.scenario.is_local_only())
            .map(|e| e.object_key.as_str()),
        will_publish_new_baseline: fresh_preview.will_publish_new_baseline,
        expected_remote_writers_at_preview: Some(!fresh_preview.remote_writer_ids.is_empty()),
        explicit_baseline_selected: confirmation.request.explicit_baseline_selection.is_some(),
        preview_fingerprint: fresh_preview.preview_fingerprint.as_prefixed_str(),
        publish_approved: confirmation.publish_approved,
        approved_binding_epoch: None,
        post_commit_db_fingerprint: None,
        post_commit_files_fingerprint: None,
        rollback_db_restored: false,
        rollback_writer_rotated: false,
        remote_publish_attempted: false,
        rollback_rel_dir: None,
        rollback_manifest_sha: None,
        installed_book_paths: Vec::new(),
        owned_installed_files: Vec::new(),
        planned_deleted_book_paths: Vec::new(),
        owned_deleted_book_paths: Vec::new(),
        cancel_dest_status: None,
        last_error: None,
        created_at: now,
        updated_at: now,
    };
    write_journal_atomic(&run_abs_dir, &journal)?;

    // 4. Phase 1 — Stage & verify all required legacy AND remote book/cover
    //    assets into `.sync-recovery/runs/<run-id>/staged/` (active library
    //    untouched; corrupt remote payloads fail closed BEFORE commit/binding!).
    let (staged_books, staged_covers) = match stage_planned_assets(
        &staged_dir,
        &fresh_preview.planned_asset_copies,
        legacy_source,
        provider.as_deref(),
        cancel,
        &mut copy_failure_hook,
    ) {
        Ok(res) => res,
        Err(err) => {
            journal.phase = if matches!(err, RecoveryError::Cancelled { .. }) {
                RecoveryRunPhase::Cancelled
            } else {
                RecoveryRunPhase::Failed
            };
            journal.last_error = Some(err.to_string());
            journal.updated_at = now;
            let _ = write_journal_atomic(&run_abs_dir, &journal);
            let _ = fs::remove_dir_all(&staged_dir);
            return Err(err);
        }
    };

    if let Some(ref mut hook) = boundary_hook {
        if let Err(reason) = hook(RecoveryBoundary::AfterStaging, &run_id) {
            return Err(RecoveryError::InterruptedAtBoundary {
                boundary: RecoveryBoundary::AfterStaging,
                run_id,
                reason,
            });
        }
    }

    // 5. Phase 2 — Build & verify complete usable local rollback snapshot
    //    BEFORE modifying any live file or SQLite row!
    cancel.check("rollback_creation")?;
    ensure_disk_journal_not_cancelled(&run_abs_dir)?;
    let available_before_rollback = space_provider.available_bytes(&db.data_dir)?;
    if available_before_rollback < estimated_needed {
        journal.phase = RecoveryRunPhase::Failed;
        journal.last_error = Some("insufficient space before rollback snapshot".to_string());
        let _ = write_journal_atomic(&run_abs_dir, &journal);
        let _ = fs::remove_dir_all(&staged_dir);
        return Err(RecoveryError::InsufficientSpace {
            required_bytes: estimated_needed,
            available_bytes: available_before_rollback,
        });
    }

    let (rollback_manifest, rollback_manifest_sha) =
        create_and_verify_rollback_copy(db, &run_id, &rollback_abs_dir, now)?;
    let backup_full_db_fp = {
        let backup_conn = Connection::open_with_flags(
            rollback_abs_dir.join(&rollback_manifest.db_backup_rel_path),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        compute_rollback_guard_db_fingerprint_on(&backup_conn, None)?
    };
    ensure_disk_journal_not_cancelled(&run_abs_dir)?;
    journal.phase = RecoveryRunPhase::RollbackVerified;
    journal.rollback_rel_dir = Some(rollback_rel_dir.clone());
    journal.rollback_manifest_sha = Some(rollback_manifest_sha.as_prefixed_str());
    journal.updated_at = now;
    write_journal_atomic(&run_abs_dir, &journal)?;

    if let Some(ref mut hook) = boundary_hook {
        if let Err(reason) = hook(RecoveryBoundary::AfterRollbackVerified, &run_id) {
            return Err(RecoveryError::InterruptedAtBoundary {
                boundary: RecoveryBoundary::AfterRollbackVerified,
                run_id,
                reason,
            });
        }
    }

    // 6. Phase 3 — Strict commit-time recheck of cancellation, LIVE account/library
    //    identity, active paths, local edits (including standalone MCP writes AND
    //    non-sync tables such as `settings` / `translations` against the actual
    //    verified rollback backup!), legacy source inventory, and remote listing
    //    BEFORE applying live writes!
    cancel.check("pre_commit_recheck")?;
    ensure_disk_journal_not_cancelled(&run_abs_dir)?;
    validate_active_library_paths(&db.data_dir)?;
    if !confirmation.request.scenario.is_local_only() {
        let dest = confirmation
            .request
            .destination
            .as_ref()
            .expect("v2 destination validated");
        if let Err(err) = verify_live_account_matches(
            dest,
            confirmation.request.observed_account_id.as_deref(),
            account_observer,
        ) {
            journal.phase = RecoveryRunPhase::Cancelled;
            journal.last_error = Some(err.to_string());
            let _ = write_journal_atomic(&run_abs_dir, &journal);
            let _ = fs::remove_dir_all(&staged_dir);
            return Err(err);
        }
    }
    let recheck_preview = preview_recovery_with_account_switch(
        db,
        &confirmation.request,
        legacy_source,
        provider.as_deref(),
        allow_account_switch_from,
    )?;
    if !recheck_preview.can_commit
        || recheck_preview.preview_fingerprint != confirmation.expected_preview_fingerprint
    {
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.last_error = Some("preview became stale or blocked at commit recheck".to_string());
        let _ = write_journal_atomic(&run_abs_dir, &journal);
        let _ = fs::remove_dir_all(&staged_dir);
        return Err(RecoveryError::StalePreview {
            reason: "state changed or became blocked between staging and commit recheck"
                .to_string(),
        });
    }

    // Re-snapshot local inventory AND whole-DB fingerprint against the verified
    // rollback backup FIRST (catching edits to `settings`, `translations`, or
    // ANY table made during `AfterRollbackVerified`!), then ensure/rotate
    // identity if v2.
    let live_full_fp_before_rot = {
        let conn = db.reader();
        compute_rollback_guard_db_fingerprint_on(&conn, None)?
    };
    if live_full_fp_before_rot != backup_full_db_fp {
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.last_error =
            Some("SQLite database modified after rollback capture before commit".to_string());
        let _ = write_journal_atomic(&run_abs_dir, &journal);
        let _ = fs::remove_dir_all(&staged_dir);
        return Err(RecoveryError::StalePreview {
            reason: "SQLite database (including non-sync tables) changed after verified rollback capture"
                .to_string(),
        });
    }

    let pre_rot_inv = inventory_local_library(db)?;
    if pre_rot_inv.db_fingerprint != fresh_preview.local_db_fingerprint
        || pre_rot_inv.files_fingerprint != fresh_preview.local_files_fingerprint
    {
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.last_error = Some("local library modified concurrently before commit".to_string());
        let _ = write_journal_atomic(&run_abs_dir, &journal);
        let _ = fs::remove_dir_all(&staged_dir);
        return Err(RecoveryError::StalePreview {
            reason: "local DB or files changed concurrently before commit".to_string(),
        });
    }
    let (local_inv, expected_db_fp_for_tx, expected_full_db_fp_for_tx) =
        if !confirmation.request.scenario.is_local_only() {
            let before_id = pre_rot_inv
                .local_sync_state
                .as_ref()
                .map(|s| (s.writer_id, s.writer_generation));
            let after_state = ensure_or_rotate_identity(db)?;
            if before_id != Some((after_state.writer_id, after_state.writer_generation)) {
                let post_rot_inv = inventory_local_library(db)?;
                let fp = post_rot_inv.db_fingerprint.clone();
                let full_fp = {
                    let conn = db.reader();
                    compute_rollback_guard_db_fingerprint_on(&conn, None)?
                };
                (post_rot_inv, fp, full_fp)
            } else {
                let fp = pre_rot_inv.db_fingerprint.clone();
                (pre_rot_inv, fp, backup_full_db_fp)
            }
        } else {
            let fp = pre_rot_inv.db_fingerprint.clone();
            (pre_rot_inv, fp, backup_full_db_fp)
        };

    // Snapshot exact pre-install digests of EVERY pre-existing file in `books/`
    // and identity/settings metadata so final pre-commit freshness & post-commit
    // unlink verification never lose or overwrite externally replaced files!
    let pre_install_file_digests = snapshot_pre_install_file_digests(&db.data_dir)?;

    // 7. Phase 4 — Install staged book files into `books/` with journal-before-
    //    install and atomic no-clobber semantics so we never overwrite an
    //    existing book or orphan and rollback only ever deletes run-owned files.
    cancel.check("applying_files")?;
    ensure_disk_journal_not_cancelled(&run_abs_dir)?;
    validate_active_library_paths(&db.data_dir)?;
    journal.phase = RecoveryRunPhase::ApplyingFiles;
    journal.updated_at = now;
    write_journal_atomic(&run_abs_dir, &journal)?;

    let mut installed_book_paths = Vec::new();
    let mut installed_book_rel_map: BTreeMap<String, String> = BTreeMap::new();
    let install_files_res: RecoveryResult<()> = (|| {
        for sb in &staged_books {
            cancel.check("install_book_file")?;
            ensure_disk_journal_not_cancelled(&run_abs_dir)?;
            if !is_safe_book_rel_path(&sb.target_rel_path) {
                return Err(RecoveryError::CorruptState(format!(
                    "unsafe target book path {:?}",
                    sb.target_rel_path
                )));
            }
            let target_abs = db.data_dir.join(&sb.target_rel_path);
            if let Some(parent) = target_abs.parent() {
                fs::create_dir_all(parent)?;
            }
            // If an identical file already occupies `target_abs`, verify it and
            // reuse without claiming ownership to delete it on rollback; if a
            // DIFFERENT file occupies `target_abs`, fail closed (no-clobber!).
            if target_abs.exists() {
                let (len, digest) = stream_hash_file(&target_abs)?;
                if len == sb.content_ref.byte_length
                    && digest.as_prefixed_str() == sb.content_ref.digest
                {
                    installed_book_paths.push(sb.target_rel_path.clone());
                    installed_book_rel_map.insert(sb.book_id.clone(), sb.target_rel_path.clone());
                    continue;
                }
                return Err(RecoveryError::StagingCopyFailed {
                    book_id: sb.book_id.clone(),
                    detail: format!(
                        "no-clobber refused overwriting existing file at {}",
                        sb.target_rel_path
                    ),
                });
            }

            // Record run ownership on disk BEFORE placing the file into `books/`!
            journal.owned_installed_files.push(OwnedInstalledFile {
                rel_path: sb.target_rel_path.clone(),
                byte_length: sb.content_ref.byte_length,
                digest: sb.content_ref.digest.clone(),
            });
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;

            let tmp_dest = db
                .data_dir
                .join("books")
                .join(format!(".recovery-{}.tmp", Uuid::new_v4()));
            copy_and_verify_file(
                &sb.staged_abs_path,
                &tmp_dest,
                &sb.content_ref.digest,
                sb.content_ref.byte_length,
            )?;
            if let Err(err) = install_file_no_clobber(&tmp_dest, &target_abs) {
                let _ = fs::remove_file(&tmp_dest);
                return Err(RecoveryError::StagingCopyFailed {
                    book_id: sb.book_id.clone(),
                    detail: format!("no-clobber install failed for {}: {err}", sb.target_rel_path),
                });
            }
            installed_book_paths.push(sb.target_rel_path.clone());
            installed_book_rel_map.insert(sb.book_id.clone(), sb.target_rel_path.clone());
        }
        Ok(())
    })();
    if let Err(err) = install_files_res {
        match undo_owned_pre_commit_files(db, &journal) {
            Ok(_) => {
                journal.phase = RecoveryRunPhase::RolledBack;
                journal.last_error = Some(err.to_string());
                let _ = write_journal_atomic(&run_abs_dir, &journal);
                let _ = fs::remove_dir_all(&staged_dir);
            }
            Err(undo_err) => {
                // Preserve `ApplyingFiles` + rollback artifacts for restart retry!
                journal.last_error = Some(format!("{err}; pre-commit undo failed: {undo_err}"));
                let _ = write_journal_atomic(&run_abs_dir, &journal);
            }
        }
        return Err(err);
    }
    journal.installed_book_paths = installed_book_paths.clone();
    write_journal_atomic(&run_abs_dir, &journal)?;

    if let Some(ref mut hook) = boundary_hook {
        if let Err(reason) = hook(RecoveryBoundary::AfterFileInstallBeforeDbCommit, &run_id) {
            return Err(RecoveryError::InterruptedAtBoundary {
                boundary: RecoveryBoundary::AfterFileInstallBeforeDbCommit,
                run_id,
                reason,
            });
        }
    }

    // 8. Phase 5 — Final boundary freshness verification + ONE atomic
    //    `BEGIN IMMEDIATE` SQLite transaction!
    //    Re-verifies live cancellation, live account identity, active library
    //    paths, every newly installed book file on disk, every pre-existing
    //    local file digest (including books slated for deletion & identity
    //    files), legacy source fingerprint, AND `local_db_fingerprint` inside
    //    the SQLite write lock!
    let final_pre_commit_check = (|| -> RecoveryResult<()> {
        cancel.check("db_commit")?;
        ensure_disk_journal_not_cancelled(&run_abs_dir)?;
        validate_active_library_paths(&db.data_dir)?;
        if let Some(ref dest) = confirmation.request.destination {
            verify_live_account_matches(
                dest,
                confirmation.request.observed_account_id.as_deref(),
                account_observer,
            )?;
        }
        verify_installed_books_and_pre_existing_files_unchanged(
            &db.data_dir,
            &staged_books,
            &pre_install_file_digests,
        )?;
        if let (Some(src), Some(expected_fp)) = (legacy_source, &fresh_preview.legacy_source_fingerprint) {
            let live_src = inventory_legacy_source(src)?;
            if &live_src.source_fingerprint != expected_fp {
                return Err(RecoveryError::StalePreview {
                    reason: "legacy source changed between file staging and SQLite commit"
                        .to_string(),
                });
            }
        }
        Ok(())
    })();
    if let Err(err) = final_pre_commit_check {
        match undo_owned_pre_commit_files(db, &journal) {
            Ok(_) => {
                journal.phase = RecoveryRunPhase::RolledBack;
                journal.last_error = Some(err.to_string());
                let _ = write_journal_atomic(&run_abs_dir, &journal);
                let _ = fs::remove_dir_all(&staged_dir);
            }
            Err(undo_err) => {
                journal.last_error = Some(format!("{err}; pre-commit undo failed: {undo_err}"));
                let _ = write_journal_atomic(&run_abs_dir, &journal);
            }
        }
        return Err(err);
    }
    let mut merged_state = fresh_preview.remote_state.clone();
    if let Some(ref enc) = fresh_preview.encoded_baseline {
        merged_state.merge_into(&enc.baseline_state)?;
    }
    if local_inv
        .local_sync_state
        .as_ref()
        .is_some_and(|s| s.capture_state != CaptureState::Inactive)
    {
        merged_state.merge_into(&local_inv.replica_state)?;
    }

    let baseline_ref = fresh_preview
        .encoded_baseline
        .as_ref()
        .map(|e| &e.baseline);
    let staged_cover_map: BTreeMap<String, &StagedCoverArtifact> = staged_covers
        .iter()
        .map(|c| (c.book_id.clone(), c))
        .collect();

    // Derive book suppressions ONLY from proven-stale deleted books AND
    // matching typed conflicts from THIS verified preview (never from arbitrary
    // caller-supplied keys!).
    let mut all_books_to_suppress = fresh_preview.suppressed_deleted_book_ids.clone();
    for conflict in &fresh_preview.conflicts {
        if conflict.requires_decision
            && conflict.kind == ConflictKind::DeletedInBaselineWithLocalEdit
            && conflict.domain == SyncDomain::Books
            && confirmation.decisions.get(&conflict.conflict_id)
                == Some(&ConflictDecisionChoice::KeepRemoteOrBaseline)
            && !all_books_to_suppress.iter().any(|b| b == &conflict.entity_id)
        {
            all_books_to_suppress.push(conflict.entity_id.clone());
        }
    }

    let (deleted_files_after_commit, binding_token_opt, post_commit_fp, post_commit_files_fp) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_recovery_schema_ready_on(&tx)?;

        // Atomic TOCTOU check inside `BEGIN IMMEDIATE` covering BOTH synced
        // tables AND whole-DB non-sync tables (`settings`, `translations`, etc.)!
        let live_db_fp = compute_local_db_fingerprint_on(&tx)?;
        let live_full_db_fp = compute_rollback_guard_db_fingerprint_on(&tx, None)?;
        if live_db_fp != expected_db_fp_for_tx || live_full_db_fp != expected_full_db_fp_for_tx {
            drop(tx);
            drop(conn);
            // Undo ONLY run-owned installed book files so a concurrent MCP
            // connection's newly imported book file and row BOTH survive intact!
            match undo_owned_pre_commit_files(db, &journal) {
                Ok(_) => {
                    journal.phase = RecoveryRunPhase::RolledBack;
                    journal.last_error = Some(
                        "concurrent SQLite write detected inside BEGIN IMMEDIATE commit lock"
                            .to_string(),
                    );
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                    let _ = fs::remove_dir_all(&staged_dir);
                }
                Err(undo_err) => {
                    journal.last_error = Some(format!(
                        "concurrent SQLite write detected; pre-commit undo failed: {undo_err}"
                    ));
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                }
            }
            return Err(RecoveryError::StalePreview {
                reason: "concurrent SQLite write (e.g. standalone MCP) occurred before commit"
                    .to_string(),
            });
        }

        // Recheck single-library destination isolation atomically inside
        // `BEGIN IMMEDIATE` BEFORE any SQLite mutation or binding!
        if let Some(ref dest) = confirmation.request.destination {
            let iso = check_destination_isolation_on(&tx, dest)?;
            if !iso.safe {
                drop(tx);
                drop(conn);
                let reason = iso.reason.unwrap_or_else(|| {
                    "cross-destination single-library history isolation check failed".to_string()
                });
                let _ = undo_owned_pre_commit_files(db, &journal);
                journal.phase = RecoveryRunPhase::RolledBack;
                journal.last_error = Some(reason.clone());
                let _ = write_journal_atomic(&run_abs_dir, &journal);
                let _ = fs::remove_dir_all(&staged_dir);
                return Err(RecoveryError::CrossDestinationHistoryConflict { reason });
            }
        }

        let local_sync = load_local_state_opt_on(&tx)?
            .ok_or_else(|| RecoveryError::CorruptState("sync_local_state missing".into()))?;
        let layered = apply_classified_local_edits_to_state(
            &mut merged_state,
            &local_inv,
            baseline_ref,
            &all_books_to_suppress,
            &confirmation.decisions,
            local_sync.writer_id,
            local_sync.counter,
        )?;
        let merged_proj = merged_state.project();

        // Project visible rows cleanly using M3c's projection engine!
        let proj_res = apply_projection_in_tx(&tx, &merged_state, &merged_proj, now)?;
        let mut deleted_book_files = proj_res.deleted_book_files;

        // Ensure installed legacy book file_paths are recorded on their visible rows.
        for (book_id, target_rel) in &installed_book_rel_map {
            tx.execute(
                "UPDATE books SET file_path = ?1, updated_at = ?2 WHERE id = ?3",
                params![target_rel, now, book_id],
            )?;
        }

        // Install verified cover blobs into `books.cover_data`.
        for (book_id, cov) in &staged_cover_map {
            tx.execute(
                "UPDATE books SET cover_data = ?1, updated_at = ?2 WHERE id = ?3",
                params![cov.bytes.as_slice(), now, book_id],
            )?;
        }

        // Suppress stale deleted books (and user-confirmed KeepRemoteOrBaseline
        // deleted books) that existed only as legacy tombstones in the baseline,
        // NEVER pruning any book that is alive in `merged_proj`.
        for dead_book_id in &all_books_to_suppress {
            if merged_proj.books.contains_key(dead_book_id) {
                continue;
            }
            if let Some(path) = tx
                .query_row(
                    "SELECT file_path FROM books WHERE id = ?1",
                    params![dead_book_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                if is_safe_book_rel_path(&path) {
                    deleted_book_files.push(path);
                }
            }
            delete_visible_book_cascade_in_tx(&tx, dead_book_id)?;
        }
        // Prune baseline-tombstoned children ONLY when NOT alive in `merged_proj`
        // (so a subsequently restored v2 child is NEVER pruned against an old tombstone!).
        if let Some(b) = baseline_ref {
            prune_baseline_tombstoned_children_in_tx(
                &tx,
                b,
                &merged_proj,
                &confirmation.decisions,
            )?;
        }

        if confirmation.request.scenario.is_local_only() {
            // Local-only copy-back: NEVER activate sync capture, NEVER write
            // `sync_destinations` or `sync_dirty_revisions`, NEVER bind!
            if let Some(ref enc) = fresh_preview.encoded_baseline {
                persist_migration_baseline_in_tx(
                    &tx,
                    enc,
                    BaselineOriginKind::LocalCopyBack,
                    &run_id,
                    false,
                    now,
                )?;
            }
        } else {
            // V2 sync mode: persist full causal ReplicaState, advance writer
            // counter / revision_seq for any newly layered unpublished local
            // edits, activate capture, and persist baseline provenance. Never
            // drop or overwrite foreign history — unsafe switches are blocked
            // before commit.
            persist_replica_state_on(&tx, &merged_state, now)?;

            let mut rev_seq = local_sync.revision_seq;
            for (domain, entity_id, secondary_id, field, author, base_sup) in &layered.dirty_fields
            {
                rev_seq = rev_seq
                    .checked_add(1)
                    .ok_or_else(|| RecoveryError::CorruptState("revision_seq overflow".into()))?;
                let base_json = serde_json::to_string(base_sup).map_err(|e| {
                    RecoveryError::CorruptState(format!("encode base_supersedes: {e}"))
                })?;
                tx.execute(
                    "INSERT INTO sync_dirty_revisions
                       (domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                        base_supersedes_json, unpublished_review_delta, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)
                     ON CONFLICT(domain, entity_id, secondary_id, field) DO UPDATE SET
                       writer_id = excluded.writer_id,
                       counter = excluded.counter,
                       revision_seq = excluded.revision_seq,
                       base_supersedes_json = excluded.base_supersedes_json,
                       updated_at = excluded.updated_at",
                    params![
                        domain_as_str(*domain),
                        entity_id,
                        secondary_id,
                        field,
                        author.writer.to_string(),
                        author.counter as i64,
                        rev_seq as i64,
                        base_json,
                        now,
                    ],
                )?;
            }
            for (vocab_id, delta) in &layered.review_deltas {
                rev_seq = rev_seq
                    .checked_add(1)
                    .ok_or_else(|| RecoveryError::CorruptState("revision_seq overflow".into()))?;
                tx.execute(
                    "INSERT INTO sync_dirty_revisions
                       (domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                        base_supersedes_json, unpublished_review_delta, updated_at)
                     VALUES ('vocab_words', ?1, '', 'reviews', ?2, ?3, ?4, '{}', ?5, ?6)
                     ON CONFLICT(domain, entity_id, secondary_id, field) DO UPDATE SET
                       writer_id = excluded.writer_id,
                       counter = excluded.counter,
                       revision_seq = excluded.revision_seq,
                       unpublished_review_delta = sync_dirty_revisions.unpublished_review_delta + excluded.unpublished_review_delta,
                       updated_at = excluded.updated_at",
                    params![
                        vocab_id,
                        local_sync.writer_id.to_string(),
                        layered.final_counter as i64,
                        rev_seq as i64,
                        *delta as i64,
                        now,
                    ],
                )?;
            }

            tx.execute(
                "UPDATE sync_local_state
                 SET counter = ?1, revision_seq = ?2, capture_state = 'active', updated_at = ?3
                 WHERE id = 1",
                params![layered.final_counter as i64, rev_seq as i64, now],
            )?;

            if let Some(ref enc) = fresh_preview.encoded_baseline {
                let origin = if fresh_preview.will_publish_new_baseline {
                    BaselineOriginKind::Established
                } else {
                    BaselineOriginKind::Joined
                };
                persist_migration_baseline_in_tx(&tx, enc, origin, &run_id, true, now)?;
            }
        }

        // Bind destination atomically inside the SAME `BEGIN IMMEDIATE`
        // transaction so a crash after commit can never leave committed
        // sync history without its destination binding or approved epoch!
        let token = if let Some(ref dest) = confirmation.request.destination {
            let last_synced_digest = if layered.dirty_fields.is_empty()
                && layered.review_deltas.is_empty()
                && !fresh_preview.will_publish_new_baseline
                && !fresh_preview.remote_writer_ids.is_empty()
            {
                let remote_fp = compute_state_fingerprint(&fresh_preview.remote_state)?;
                let merged_fp = compute_state_fingerprint(&merged_state)?;
                (remote_fp == merged_fp).then(|| merged_fp.as_prefixed_str())
            } else {
                None
            };
            Some(bind_destination_in_tx_with_switch(
                &tx,
                dest,
                confirmation.request.protection_mode,
                last_synced_digest.as_deref(),
                now,
                allow_account_switch_from,
            )?)
        } else {
            None
        };

        let approved_epoch_i64 = token.as_ref().map(|t| t.binding_epoch as i64);

        // Persist durable recovery run row inside the same SQLite transaction.
        tx.execute(
            "INSERT INTO sync_recovery_runs
               (run_id, scenario, phase, provider, account_id, library_id, baseline_id,
                preview_fingerprint, publish_approved, approved_binding_epoch,
                post_commit_db_fingerprint, rollback_rel_dir, rollback_manifest_sha,
                last_error, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12, NULL, ?13, ?13)",
            params![
                run_id,
                confirmation.request.scenario.db_str(),
                RecoveryRunPhase::DbCommitted.as_str(),
                journal.provider,
                journal.account_id,
                journal.library_id,
                journal.baseline_id,
                journal.preview_fingerprint,
                i64::from(confirmation.publish_approved),
                approved_epoch_i64,
                rollback_rel_dir,
                rollback_manifest_sha.as_prefixed_str(),
                now,
            ],
        )?;

        // Capture whole-DB rollback guard fingerprint AND expected post-commit
        // files fingerprint INSIDE the SAME `BEGIN IMMEDIATE` transaction so
        // there is ZERO post-commit crash window leaving `post_commit_files_fingerprint`
        // NULL!
        let post_commit_fp =
            compute_rollback_guard_db_fingerprint_on(&tx, Some(&run_id))?.as_prefixed_str();
        let surviving_live_canon: BTreeSet<String> = {
            let mut stmt = tx.prepare("SELECT file_path FROM books")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|p| canonical_rel_path_key(&p))
                .collect()
        };
        let pre_by_canon: BTreeMap<String, &(u64, String)> = pre_install_file_digests
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|d| (canonical_rel_path_key(k), d)))
            .collect();
        let mut will_unlink_canon = BTreeSet::new();
        for rel in &deleted_book_files {
            if !is_safe_book_rel_path(rel) {
                continue;
            }
            let canon = canonical_rel_path_key(rel);
            if surviving_live_canon.contains(&canon) {
                continue;
            }
            if ensure_no_symlink_components_under(&db.data_dir, rel).is_err() {
                continue;
            }
            if let Some(&(exp_len, ref exp_dig)) = pre_by_canon.get(&canon) {
                let abs = db.data_dir.join(rel);
                if let Ok(meta) = fs::symlink_metadata(&abs) {
                    if !meta.file_type().is_symlink() && meta.is_file() {
                        if let Ok((len, dig)) = stream_hash_file(&abs) {
                            if len == *exp_len && dig.as_prefixed_str() == *exp_dig {
                                will_unlink_canon.insert(canon);
                            }
                        }
                    }
                }
            }
        }
        let post_commit_files_fp = compute_rollback_guard_files_fingerprint_with_unlinks(
            &db.data_dir,
            &rollback_manifest,
            &journal,
            &will_unlink_canon,
        )?;
        tx.execute(
            "UPDATE sync_recovery_runs
             SET post_commit_db_fingerprint = ?1, post_commit_files_fingerprint = ?2
             WHERE run_id = ?3",
            params![post_commit_fp, post_commit_files_fp, run_id],
        )?;

        // Persist exact deletion intent to the on-disk journal BEFORE commit &
        // unlink (keeping `journal.phase` as `ApplyingFiles` until after
        // `AfterDbCommitBeforeJournalUpdate`) so a crash during unlink still
        // retains full deletion intent for rollback/repair!
        if !deleted_book_files.is_empty() {
            journal.planned_deleted_book_paths = deleted_book_files.clone();
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;
        }

        tx.commit()?;
        drop(conn);

        // Safely unlink deleted book files AFTER commit ONLY when their live
        // path is NOT referenced by any surviving book row AND their live
        // bytes still match their pre-install digests!
        unlink_deleted_book_files_verified(db, &deleted_book_files, &pre_install_file_digests);

        (deleted_book_files, token, post_commit_fp, post_commit_files_fp)
    };

    if let Some(ref mut hook) = boundary_hook {
        if let Err(reason) = hook(RecoveryBoundary::AfterDbCommitBeforeJournalUpdate, &run_id) {
            return Err(RecoveryError::InterruptedAtBoundary {
                boundary: RecoveryBoundary::AfterDbCommitBeforeJournalUpdate,
                run_id,
                reason,
            });
        }
    }

    journal.phase = RecoveryRunPhase::DbCommitted;
    journal.approved_binding_epoch = binding_token_opt.as_ref().map(|t| t.binding_epoch);
    journal.post_commit_db_fingerprint = Some(post_commit_fp.clone());
    journal.post_commit_files_fingerprint = Some(post_commit_files_fp.clone());
    journal.owned_deleted_book_paths = deleted_files_after_commit;
    journal.updated_at = now;
    write_journal_atomic(&run_abs_dir, &journal)?;

    if let Some(ref mut hook) = boundary_hook {
        if let Err(reason) = hook(RecoveryBoundary::AfterDbCommitBeforePublish, &run_id) {
            return Err(RecoveryError::InterruptedAtBoundary {
                boundary: RecoveryBoundary::AfterDbCommitBeforePublish,
                run_id,
                reason,
            });
        }
    }

    // 9. Phase 6 — Local-only finalization OR explicitly approved v2 publish &
    //    reconcile! (Always update authoritative SQLite phase FIRST, then journal!)
    if confirmation.request.scenario.is_local_only() {
        // NEVER overwrite `post_commit_db_fingerprint` or
        // `post_commit_files_fingerprint` during local-only finalization so any
        // concurrent edit made after commit is NEVER absorbed into rollback guard!
        update_run_phase_in_db(db, &run_id, RecoveryRunPhase::Completed, None, now)?;
        journal.phase = RecoveryRunPhase::Completed;
        journal.updated_at = now;
        write_journal_atomic(&run_abs_dir, &journal)?;
        let _ = fs::remove_dir_all(&staged_dir);

        return Ok(CommitRecoveryReport {
            run_id,
            scenario: confirmation.request.scenario,
            phase: RecoveryRunPhase::Completed,
            rollback_rel_dir,
            rollback_manifest_sha,
            baseline_id: fresh_preview.established_or_joined_baseline_id,
            baseline_object_key: None,
            baseline_put_outcome: None,
            binding_token: None,
            publish_outcome: None,
            reconcile_report: None,
            books_staged_locally: staged_books.len(),
            covers_staged_locally: staged_covers.len(),
            awaiting_remote_confirmation: false,
        });
    }

    let binding_token = binding_token_opt.expect("v2 scenario bound destination");
    let prov = provider.expect("v2 scenario has provider");

    // Enforce live cancellation, live account identity, AND active matching
    // `approved_binding_epoch` BEFORE the first remote PUT! Persist the disk
    // `Cancelled` marker FIRST so even if the subsequent SQLite revocation
    // fails transiently, reopening and resuming retries the revocation and can
    // NEVER silently publish!
    if let Err(err) = cancel
        .check("publish_phase")
        .and_then(|()| ensure_disk_journal_not_cancelled(&run_abs_dir))
    {
        let reason = err.to_string();
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.cancel_dest_status = Some("disconnected".to_string());
        journal.last_error = Some(reason.clone());
        journal.updated_at = now;
        let disk_res = write_journal_atomic(&run_abs_dir, &journal);

        let new_fp = revoke_binding_and_cancel_run_in_tx(
            db,
            &run_id,
            &binding_token.destination,
            binding_token.binding_epoch,
            "disconnected",
            &reason,
            Some(CancelGuardContext::ExactDb {
                expected_db_fp: &post_commit_fp,
                expected_files_fp: &post_commit_files_fp,
                manifest: &rollback_manifest,
                journal: &journal,
            }),
            now,
        )?;
        if let Some(fp) = new_fp {
            journal.post_commit_db_fingerprint = Some(fp);
            if disk_res.is_ok() {
                write_journal_atomic(&run_abs_dir, &journal)?;
            }
        }
        disk_res?;
        return Err(err);
    }
    if let Err(err) = verify_live_account_matches(
        &binding_token.destination,
        confirmation.request.observed_account_id.as_deref(),
        account_observer,
    ) {
        let reason = err.to_string();
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.cancel_dest_status = Some("paused_account_mismatch".to_string());
        journal.last_error = Some(reason.clone());
        journal.updated_at = now;
        let disk_res = write_journal_atomic(&run_abs_dir, &journal);

        let new_fp = revoke_binding_and_cancel_run_in_tx(
            db,
            &run_id,
            &binding_token.destination,
            binding_token.binding_epoch,
            "paused_account_mismatch",
            &reason,
            Some(CancelGuardContext::ExactDb {
                expected_db_fp: &post_commit_fp,
                expected_files_fp: &post_commit_files_fp,
                manifest: &rollback_manifest,
                journal: &journal,
            }),
            now,
        )?;
        if let Some(fp) = new_fp {
            journal.post_commit_db_fingerprint = Some(fp);
            if disk_res.is_ok() {
                write_journal_atomic(&run_abs_dir, &journal)?;
            }
        }
        disk_res?;
        return Err(err);
    }
    if let Err(err) = verify_active_binding_matches_epoch(
        db,
        &binding_token.destination,
        binding_token.binding_epoch,
    ) {
        let reason = err.to_string();
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.last_error = Some(reason.clone());
        journal.updated_at = now;
        let disk_res = write_journal_atomic(&run_abs_dir, &journal);
        update_run_phase_in_db(db, &run_id, RecoveryRunPhase::Cancelled, Some(&reason), now)?;
        disk_res?;
        return Err(err);
    }

    // Re-verify remote writers and `migrations/` BEFORE sending the first PUT so
    // any mixed-mode or competing remote object that appeared after preview/commit
    // fails closed with zero PUTs and retains the verified rollback backup!
    if let Err(err) = verify_remote_safe_before_publish(
        db,
        &binding_token.destination,
        prov,
        confirmation.request.protection_mode,
        confirmation.request.runtime_mode,
        confirmation.request.scenario,
        fresh_preview.will_publish_new_baseline,
        Some(!fresh_preview.remote_writer_ids.is_empty()),
        false,
        fresh_preview.established_or_joined_baseline_id.as_ref(),
        fresh_preview.encoded_baseline.as_ref().map(|e| &e.object_key),
        fresh_preview.encoded_baseline.as_ref().map(|e| e.bytes.as_slice()),
        confirmation.request.explicit_baseline_selection.is_some(),
    ) {
        let reason = err.to_string();
        journal.last_error = Some(reason.clone());
        journal.updated_at = now;
        let _ = update_run_phase_in_db(db, &run_id, RecoveryRunPhase::DbCommitted, Some(&reason), now);
        let _ = write_journal_atomic(&run_abs_dir, &journal);
        return Err(err);
    }

    let (pre_pub_unchanged, pre_pub_non_sync_fp) = {
        let conn = db.reader();
        ensure_recovery_schema_ready_on(&conn)?;
        let live_full = compute_rollback_guard_db_fingerprint_on(&conn, Some(&run_id))?
            .as_prefixed_str();
        let live_non_sync = compute_non_sync_db_fingerprint_on(&conn)?;
        let live_files =
            compute_rollback_guard_files_fingerprint(&db.data_dir, &rollback_manifest, &journal)?;
        (
            live_full == post_commit_fp && live_files == post_commit_files_fp,
            live_non_sync,
        )
    };
    // Wire cooperative recovery cancellation into the provider boundary for the
    // duration of coordinated publication (restored unconditionally on drop),
    // and durably persist cancellation + binding disconnect if cancelled before
    // or during publication so restart cannot continue publishing!
    //
    // Check sibling libraries and incomplete discovery BEFORE setting
    // `remote_publish_attempted = true` or sending any baseline/writer PUT:
    // - Known siblings keep `remote_publish_attempted` false, carry the exact
    //   sibling IDs through read-only reconciliation so a changing listing
    //   cannot publish/prune without the baseline, and hold the run cleanly at
    //   `Publishing`.
    // - Incomplete sibling/container discovery fails closed at `DbCommitted`
    //   with zero writes and the rollback backup intact.
    let publish_res = {
        let cancel_guard = ExternalCancelGuard::attach(prov, Arc::clone(&cancel.cancelled));
        let prov = &mut *cancel_guard.provider;
        let lib_prefix = ObjectKey::library_prefix(&binding_token.destination.library_id);

        let pre_siblings_res = prov.discover_sibling_libraries().map(|mut sibs| {
            sibs.retain(|id| *id != binding_token.destination.library_id);
            sibs.sort();
            sibs.dedup();
            sibs
        });
        match pre_siblings_res {
            Err(err) => {
                let rec_err = RecoveryError::from(err);
                let reason = rec_err.to_string();
                journal.last_error = Some(reason.clone());
                journal.updated_at = now;
                let _ = update_run_phase_in_db(
                    db,
                    &run_id,
                    RecoveryRunPhase::DbCommitted,
                    Some(&reason),
                    now,
                );
                let _ = write_journal_atomic(&run_abs_dir, &journal);
                Err(rec_err)
            }
            Ok(pre_siblings) if !pre_siblings.is_empty() => {
                update_run_phase_in_db(db, &run_id, RecoveryRunPhase::Publishing, None, now)?;
                journal.phase = RecoveryRunPhase::Publishing;
                journal.updated_at = now;
                write_journal_atomic(&run_abs_dir, &journal)?;

                reconcile_with_known_siblings(
                    db,
                    &binding_token,
                    confirmation.request.runtime_mode,
                    prov,
                    ReconcileTrigger::Manual,
                    &ReconcileOptions {
                        observed_account_id: confirmation.request.observed_account_id.clone(),
                        now_ms: Some(now),
                        force_retry_failed: true,
                        retry_cancelled: false,
                        verify_local_integrity: true,
                        abort_flag: Some(Arc::clone(&cancel.cancelled)),
                    },
                    &pre_siblings,
                )
                .map_err(RecoveryError::from)
                .map(|rec_out| {
                    let pub_clone = rec_out.publish.clone();
                    (None, Some(pub_clone), Some(rec_out), true)
                })
            }
            Ok(_) => {
                if let Some(reason) = prov.unresolved_discovery_reason(&lib_prefix) {
                    let err = RecoveryError::CorruptState(format!(
                        "incomplete_discovery ({reason}); publication refused and rollback backup retained"
                    ));
                    let err_str = err.to_string();
                    journal.last_error = Some(err_str.clone());
                    journal.updated_at = now;
                    let _ = update_run_phase_in_db(
                        db,
                        &run_id,
                        RecoveryRunPhase::DbCommitted,
                        Some(&err_str),
                        now,
                    );
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                    Err(err)
                } else {
                    update_run_phase_in_db(db, &run_id, RecoveryRunPhase::Publishing, None, now)?;
                    journal.phase = RecoveryRunPhase::Publishing;
                    journal.remote_publish_attempted = true;
                    journal.updated_at = now;
                    write_journal_atomic(&run_abs_dir, &journal)?;

                    let baseline_res = publish_baseline_if_needed(
                        &fresh_preview.encoded_baseline,
                        fresh_preview.will_publish_new_baseline,
                        prov,
                    );
                    match baseline_res {
                        Err(err) => Err(err),
                        Ok((baseline_put_outcome, baseline_confirmed)) => {
                            if let Err(err) = cancel.check("after_baseline_before_writer_publish") {
                                Err(err)
                            } else if fresh_preview.remote_writer_ids.is_empty() {
                                publish_cycle_with_remote_check_and_abort(
                                    db,
                                    &binding_token,
                                    confirmation.request.runtime_mode,
                                    prov,
                                    Some(cancel.cancelled.as_ref()),
                                    |db, token, runtime_mode, provider| {
                                        let rc = check_remote_compatibility_and_forks(
                                            db,
                                            token,
                                            runtime_mode,
                                            provider,
                                        )?;
                                        let lp = ObjectKey::library_prefix(
                                            &token.destination.library_id,
                                        );
                                        let sib_guard = match provider.discover_sibling_libraries()
                                        {
                                            Ok(mut sibs) => {
                                                sibs.retain(|id| {
                                                    *id != token.destination.library_id
                                                });
                                                if !sibs.is_empty() {
                                                    Some(ProviderError::Transient {
                                                        key: Box::new(ObjectKey::blob(
                                                            token.destination.library_id.clone(),
                                                            Sha256Digest::from_bytes(&[]),
                                                        )),
                                                        reason: format!(
                                                            "ambiguous_sibling_libraries: {} unexpected sibling library(ies) detected; outbound writes paused",
                                                            sibs.len()
                                                        ),
                                                    })
                                                } else {
                                                    provider
                                                        .unresolved_discovery_reason(&lp)
                                                        .map(|reason| ProviderError::Transient {
                                                            key: Box::new(ObjectKey::blob(
                                                                token
                                                                    .destination
                                                                    .library_id
                                                                    .clone(),
                                                                Sha256Digest::from_bytes(&[]),
                                                            )),
                                                            reason: format!(
                                                                "incomplete_discovery ({reason}); refusing unsafe publication"
                                                            ),
                                                        })
                                                }
                                            }
                                            Err(err) => Some(err),
                                        };
                                        Ok::<_, DurablePublishError>((rc, sib_guard))
                                    },
                                )
                                .map_err(RecoveryError::from)
                                .map(|pub_out| {
                                    let pub_done = matches!(
                                        pub_out,
                                        PublishCycleOutcome::Confirmed { .. }
                                            | PublishCycleOutcome::UpToDate { .. }
                                    );
                                    (
                                        baseline_put_outcome,
                                        Some(pub_out),
                                        None,
                                        !(pub_done && baseline_confirmed),
                                    )
                                })
                            } else {
                                reconcile(
                                    db,
                                    &binding_token,
                                    confirmation.request.runtime_mode,
                                    prov,
                                    ReconcileTrigger::Manual,
                                    &ReconcileOptions {
                                        observed_account_id: confirmation
                                            .request
                                            .observed_account_id
                                            .clone(),
                                        now_ms: Some(now),
                                        force_retry_failed: true,
                                        retry_cancelled: false,
                                        verify_local_integrity: true,
                                        abort_flag: Some(Arc::clone(&cancel.cancelled)),
                                    },
                                )
                                .map_err(RecoveryError::from)
                                .map(|rec_out| {
                                    let pub_done = matches!(
                                        rec_out.publish,
                                        PublishCycleOutcome::Confirmed { .. }
                                            | PublishCycleOutcome::UpToDate { .. }
                                    );
                                    let pub_clone = rec_out.publish.clone();
                                    let waiting = !(pub_done
                                        && baseline_confirmed
                                        && rec_out.verified_complete);
                                    (
                                        baseline_put_outcome,
                                        Some(pub_clone),
                                        Some(rec_out),
                                        waiting,
                                    )
                                })
                            }
                        }
                    }
                }
            }
        }
    };

    if cancel.is_cancelled() {
        let cancel_err = RecoveryError::Cancelled {
            reason: "cancelled during coordinated publication".to_string(),
        };
        let reason = cancel_err.to_string();
        journal.phase = RecoveryRunPhase::Cancelled;
        journal.cancel_dest_status = Some("disconnected".to_string());
        journal.last_error = Some(reason.clone());
        journal.updated_at = now;
        let disk_res = write_journal_atomic(&run_abs_dir, &journal);
        let new_fp = revoke_binding_and_cancel_run_in_tx(
            db,
            &run_id,
            &binding_token.destination,
            binding_token.binding_epoch,
            "disconnected",
            &reason,
            if pre_pub_unchanged {
                Some(CancelGuardContext::PublicationOwned {
                    pre_pub_non_sync_fp: &pre_pub_non_sync_fp,
                    expected_files_fp: &post_commit_files_fp,
                    manifest: &rollback_manifest,
                    journal: &journal,
                })
            } else {
                None
            },
            now,
        )?;
        if let Some(fp) = new_fp {
            journal.post_commit_db_fingerprint = Some(fp);
            if disk_res.is_ok() {
                write_journal_atomic(&run_abs_dir, &journal)?;
            }
        }
        disk_res?;
        return Err(cancel_err);
    }

    let (baseline_put_outcome, publish_outcome, reconcile_report, awaiting_remote_confirmation) =
        publish_res?;

    // Snapshot the exact post-publish whole-DB fingerprint BEFORE calling
    // `AfterPublishBeforeFinalize` so any concurrent edit made during that
    // boundary (or to non-sync tables/files during publish) is NEVER absorbed
    // into rollback guards!
    let after_pub_full_db_fp = capture_rollback_guard_db_fingerprint(db, &run_id)?;

    if let Some(ref mut hook) = boundary_hook {
        if let Err(reason) = hook(RecoveryBoundary::AfterPublishBeforeFinalize, &run_id) {
            return Err(RecoveryError::InterruptedAtBoundary {
                boundary: RecoveryBoundary::AfterPublishBeforeFinalize,
                run_id,
                reason,
            });
        }
    }

    let final_phase = if awaiting_remote_confirmation {
        RecoveryRunPhase::Publishing
    } else {
        RecoveryRunPhase::Completed
    };
    if let Some(updated_db_fp) = finalize_v2_phase_and_preserve_guard_in_tx(
        db,
        &run_id,
        final_phase,
        pre_pub_unchanged,
        &pre_pub_non_sync_fp,
        &after_pub_full_db_fp,
        &post_commit_files_fp,
        &rollback_manifest,
        &journal,
        now,
    )? {
        journal.post_commit_db_fingerprint = Some(updated_db_fp);
    }
    journal.phase = final_phase;
    journal.updated_at = now;
    write_journal_atomic(&run_abs_dir, &journal)?;
    let _ = fs::remove_dir_all(&staged_dir);

    Ok(CommitRecoveryReport {
        run_id,
        scenario: confirmation.request.scenario,
        phase: final_phase,
        rollback_rel_dir,
        rollback_manifest_sha,
        baseline_id: fresh_preview.established_or_joined_baseline_id,
        baseline_object_key: fresh_preview.encoded_baseline.map(|e| e.object_key),
        baseline_put_outcome,
        binding_token: Some(binding_token),
        publish_outcome,
        reconcile_report,
        books_staged_locally: staged_books.len(),
        covers_staged_locally: staged_covers.len(),
        awaiting_remote_confirmation,
    })
}

/// Resume an interrupted recovery run cleanly after a crash or process restart.
///
/// Reconciles the file journal against authoritative SQLite `sync_recovery_runs`
/// FIRST so a crash between SQLite commit and file-journal update never deletes
/// committed book files. Also completes interrupted `RollingBack` runs, undoes
/// ONLY run-owned pre-commit files on `ApplyingFiles`, and enforces active
/// matching account + approved `binding_epoch` before any remote PUT!
/// Strict canonical validation for core-minted recovery run IDs (`rec-<uuid>`
/// matching `format!("rec-{}", Uuid::new_v4())`). Rejects path traversal,
/// separators, uppercase/non-canonical variants, and arbitrary strings before
/// any filesystem join or journal read.
pub fn validate_canonical_run_id(run_id: &str) -> RecoveryResult<()> {
    let valid = run_id
        .strip_prefix("rec-")
        .and_then(|rest| {
            Uuid::parse_str(rest)
                .ok()
                .map(|u| u.hyphenated().to_string() == rest)
        })
        .unwrap_or(false);
    if !valid {
        return Err(RecoveryError::CorruptState(
            "invalid canonical recovery run_id".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_contained_run_dir(data_dir: &Path, run_id: &str) -> RecoveryResult<PathBuf> {
    validate_canonical_run_id(run_id)?;
    let runs_root = data_dir.join(RECOVERY_RUNS_REL_DIR);
    let root_meta = fs::symlink_metadata(&runs_root).map_err(|_| {
        RecoveryError::CorruptState("recovery runs directory does not exist".to_string())
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(RecoveryError::CorruptState(
            "recovery runs directory is not a real directory".to_string(),
        ));
    }
    let canon_root = fs::canonicalize(&runs_root).map_err(|e| {
        RecoveryError::CorruptState(format!("canonicalize recovery runs root: {e}"))
    })?;
    let run_abs_dir = runs_root.join(run_id);
    let run_meta = fs::symlink_metadata(&run_abs_dir).map_err(|_| {
        RecoveryError::CorruptState("recovery run directory does not exist".to_string())
    })?;
    if run_meta.file_type().is_symlink() || !run_meta.is_dir() {
        return Err(RecoveryError::CorruptState(
            "recovery run directory is not a real non-symlink directory".to_string(),
        ));
    }
    let canon_run = fs::canonicalize(&run_abs_dir)
        .map_err(|e| RecoveryError::CorruptState(format!("canonicalize recovery run dir: {e}")))?;
    if !canon_run.starts_with(&canon_root) || canon_run == canon_root {
        return Err(RecoveryError::CorruptState(
            "recovery run directory escapes runs root".to_string(),
        ));
    }
    let journal_path = run_abs_dir.join("journal.json");
    let j_meta = fs::symlink_metadata(&journal_path).map_err(|_| {
        RecoveryError::CorruptState("recovery journal does not exist".to_string())
    })?;
    if j_meta.file_type().is_symlink() || !j_meta.is_file() {
        return Err(RecoveryError::CorruptState(
            "recovery journal is not a regular non-symlink file".to_string(),
        ));
    }
    Ok(run_abs_dir)
}

/// Read-only verification that `run_id` is a valid, contained recovery run
/// whose verified rollback snapshot exists and is NOT stale against live
/// SQLite + disk state. Mutates NOTHING so callers can validate before
/// stopping an active sync worker.
pub fn precheck_rollback_eligibility(db: &Db, run_id: &str) -> RecoveryResult<()> {
    validate_active_library_paths(&db.data_dir)?;
    let run_abs_dir = validate_contained_run_dir(&db.data_dir, run_id)?;
    let mut journal = read_journal(&run_abs_dir)?;
    if journal.run_id != run_id {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "journal run_id mismatch".to_string(),
        });
    }
    if journal.phase != RecoveryRunPhase::RollingBack {
        reconcile_journal_with_db(db, run_id, &mut journal)?;
    }
    if matches!(
        journal.phase,
        RecoveryRunPhase::RolledBack
            | RecoveryRunPhase::Staging
            | RecoveryRunPhase::RollbackVerified
            | RecoveryRunPhase::ApplyingFiles
    ) {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!("run in phase {} cannot be rolled back", journal.phase.as_str()),
        });
    }
    // Preserve guarded rollback for post-commit verified cancellations
    // (e.g. pre-publish cancel or account mismatch that recorded
    // `post_commit_db_fingerprint`), while still rejecting pre-commit
    // cancellations that never committed local data.
    if journal.phase == RecoveryRunPhase::Cancelled && journal.post_commit_db_fingerprint.is_none()
    {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "pre-commit cancelled run has no committed state to roll back".to_string(),
        });
    }
    let expected_rb_rel = format!("{RECOVERY_RUNS_REL_DIR}/{run_id}/rollback");
    let rb_rel = journal.rollback_rel_dir.clone().ok_or_else(|| {
        RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "run has no rollback directory".to_string(),
        }
    })?;
    if rb_rel != expected_rb_rel {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "journal rollback_rel_dir mismatch".to_string(),
        });
    }
    let expected_manifest_sha = journal.rollback_manifest_sha.clone().ok_or_else(|| {
        RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "run has no rollback manifest digest".to_string(),
        }
    })?;
    let rb_abs = db.data_dir.join(&rb_rel);
    let (manifest, _) = verify_rollback_dir_integrity(&rb_abs, &expected_manifest_sha, run_id)?;

    let conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let run_row_phase: Option<String> = conn
        .query_row(
            "SELECT phase FROM sync_recovery_runs WHERE run_id = ?1",
            params![run_id],
            |r| r.get(0),
        )
        .optional()?;
    if journal.phase == RecoveryRunPhase::RollingBack && run_row_phase.is_none() {
        return Ok(());
    }
    verify_rollback_not_stale_on_conn(&conn, &db.data_dir, run_id, &journal, &manifest, &rb_rel)
}

/// Mark any in-progress `Publishing` / `DbCommitted` recovery run for a
/// disconnected destination as cleanly `Cancelled` while keeping ALL local
/// books, annotations, and separate dirty/staged sync history intact so
/// restarting after disconnect never strands the user demanding revoked consent.
pub fn mark_pending_publication_cancelled_on_disconnect(
    db: &Db,
    dest: &DestinationKey,
) -> RecoveryResult<usize> {
    let now = chrono::Utc::now().timestamp_millis();
    let run_ids: Vec<String> = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT run_id FROM sync_recovery_runs
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND phase IN ('db_committed', 'publishing')",
            )?;
            let rows = stmt
                .query_map(
                    params![dest.provider, dest.account_id, dest.library_id.as_str()],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for id in &ids {
            tx.execute(
                "UPDATE sync_recovery_runs
                 SET phase = 'cancelled', last_error = 'disconnected_before_remote_confirmation',
                     updated_at = ?1
                 WHERE run_id = ?2",
                params![now, id],
            )?;
        }
        tx.commit()?;
        ids
    };

    for id in &run_ids {
        if let Ok(run_abs_dir) = validate_contained_run_dir(&db.data_dir, id) {
            if let Ok(mut journal) = read_journal(&run_abs_dir) {
                if journal.run_id == *id {
                    journal.phase = RecoveryRunPhase::Cancelled;
                    journal.last_error =
                        Some("disconnected_before_remote_confirmation".to_string());
                    journal.updated_at = now;
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                }
            }
        }
    }
    Ok(run_ids.len())
}

pub fn resume_recovery<P: SyncObjectProvider>(
    db: &Db,
    run_id: &str,
    provider: Option<&mut P>,
    runtime_mode: PublicationRuntimeMode,
    observed_account_id: Option<&str>,
    now_ms: Option<i64>,
) -> RecoveryResult<ResumeRecoveryReport> {
    resume_recovery_cancellable(
        db,
        run_id,
        provider,
        runtime_mode,
        observed_account_id,
        None,
        now_ms,
    )
}

/// Same as `resume_recovery`, with optional cooperative cancellation wired
/// through the existing `ExternalCancelGuard` on the provider and into
/// `ReconcileOptions::abort_flag` so disconnect/shutdown/reset cancels an
/// in-flight resume without issuing further PUTs or finalizing after cancel.
pub fn resume_recovery_cancellable<P: SyncObjectProvider>(
    db: &Db,
    run_id: &str,
    provider: Option<&mut P>,
    runtime_mode: PublicationRuntimeMode,
    observed_account_id: Option<&str>,
    cancel: Option<&CancellationToken>,
    now_ms: Option<i64>,
) -> RecoveryResult<ResumeRecoveryReport> {
    let now = now_ms.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    validate_active_library_paths(&db.data_dir)?;
    let run_abs_dir = validate_contained_run_dir(&db.data_dir, run_id)?;
    let mut journal = read_journal(&run_abs_dir)?;
    if journal.run_id != run_id {
        return Err(RecoveryError::CorruptState(
            "journal run_id does not match requested run_id".to_string(),
        ));
    }

    // Authoritative SQLite reconciliation: once `sync_recovery_runs` has a
    // committed row for `run_id`, SQLite wins over any stale pre-commit file
    // journal (unless explicit rollback already began via `RollingBack`!).
    // Defer rewriting the reconciled journal to disk until after cancellation
    // and account-mismatch checks so a read-only run directory can NEVER
    // suppress durable SQLite binding revocation!
    if journal.phase != RecoveryRunPhase::RollingBack {
        reconcile_journal_with_db(db, run_id, &mut journal)?;
    }

    let previous_phase = journal.phase;

    match previous_phase {
        RecoveryRunPhase::Completed | RecoveryRunPhase::RolledBack => {
            let _ = write_journal_atomic(&run_abs_dir, &journal);
            Ok(ResumeRecoveryReport {
                run_id: run_id.to_string(),
                previous_phase,
                final_phase: previous_phase,
                restored_from_rollback: false,
                baseline_confirmed: previous_phase == RecoveryRunPhase::Completed,
                publish_outcome: None,
                reconcile_report: None,
            })
        }
        RecoveryRunPhase::Cancelled => {
            // Ensure any matching approved binding that is STILL active (or
            // whose SQLite `sync_recovery_runs.phase` is not yet `'cancelled'`
            // after a prior revocation persistence failure) is durably revoked
            // on resume! If already inactive AND `'cancelled'`, leave SQLite
            // untouched so rollback guards stay valid.
            let db_phase_cancelled: bool = {
                let conn = db.reader();
                conn.query_row(
                    "SELECT phase FROM sync_recovery_runs WHERE run_id = ?1",
                    params![run_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .is_none_or(|p| p == RecoveryRunPhase::Cancelled.as_str())
            };
            if let (Some(epoch), Some(prov_name), Some(acct), Some(lib_raw)) = (
                journal.approved_binding_epoch,
                journal.provider.as_deref(),
                journal.account_id.as_deref(),
                journal.library_id.as_deref(),
            ) {
                if let Ok(lib_id) = LibraryId::parse(lib_raw.to_string()) {
                    if let Ok(dest) = DestinationKey::new(prov_name, acct, lib_id) {
                        let still_active = load_destination(db, &dest)?
                            .is_some_and(|d| d.is_active && d.binding_epoch == epoch);
                        if still_active || !db_phase_cancelled {
                            let dest_status = journal
                                .cancel_dest_status
                                .as_deref()
                                .unwrap_or("disconnected");
                            let reason = journal
                                .last_error
                                .as_deref()
                                .unwrap_or("recovery run cancelled before publication");
                            let verified_manifest_opt = match (
                                journal.rollback_rel_dir.as_deref(),
                                journal.rollback_manifest_sha.as_deref(),
                            ) {
                                (Some(rb_rel), Some(rb_sha)) => verify_rollback_dir_integrity(
                                    &db.data_dir.join(rb_rel),
                                    rb_sha,
                                    run_id,
                                )
                                .ok()
                                .map(|(m, _)| m),
                                _ => None,
                            };
                            let guard_ctx = match (
                                journal.post_commit_db_fingerprint.as_deref(),
                                journal.post_commit_files_fingerprint.as_deref(),
                                verified_manifest_opt.as_ref(),
                            ) {
                                (Some(exp_db), Some(exp_files), Some(manifest)) => {
                                    Some(CancelGuardContext::ExactDb {
                                        expected_db_fp: exp_db,
                                        expected_files_fp: exp_files,
                                        manifest,
                                        journal: &journal,
                                    })
                                }
                                _ => None,
                            };
                            let new_fp = revoke_binding_and_cancel_run_in_tx(
                                db,
                                run_id,
                                &dest,
                                epoch,
                                dest_status,
                                reason,
                                guard_ctx,
                                now,
                            )?;
                            if let Some(fp) = new_fp {
                                journal.post_commit_db_fingerprint = Some(fp);
                            }
                        }
                    }
                }
            } else if !db_phase_cancelled {
                let reason = journal
                    .last_error
                    .as_deref()
                    .unwrap_or("recovery run cancelled before publication");
                update_run_phase_in_db(db, run_id, RecoveryRunPhase::Cancelled, Some(reason), now)?;
            }
            let _ = write_journal_atomic(&run_abs_dir, &journal);
            Ok(ResumeRecoveryReport {
                run_id: run_id.to_string(),
                previous_phase,
                final_phase: RecoveryRunPhase::Cancelled,
                restored_from_rollback: false,
                baseline_confirmed: false,
                publish_outcome: None,
                reconcile_report: None,
            })
        }
        RecoveryRunPhase::RollingBack => {
            // Complete an explicit rollback that was interrupted after DB
            // restore and before finishing file restoration!
            let _ = rollback_recovery_run_with_hook(db, run_id, None)?;
            Ok(ResumeRecoveryReport {
                run_id: run_id.to_string(),
                previous_phase,
                final_phase: RecoveryRunPhase::RolledBack,
                restored_from_rollback: true,
                baseline_confirmed: false,
                publish_outcome: None,
                reconcile_report: None,
            })
        }
        RecoveryRunPhase::Staging | RecoveryRunPhase::RollbackVerified | RecoveryRunPhase::Failed => {
            let _ = fs::remove_dir_all(run_abs_dir.join("staged"));
            journal.phase = RecoveryRunPhase::Cancelled;
            journal.last_error = Some("aborted pre-commit interrupted run cleanly on restart".into());
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;
            Ok(ResumeRecoveryReport {
                run_id: run_id.to_string(),
                previous_phase,
                final_phase: RecoveryRunPhase::Cancelled,
                restored_from_rollback: false,
                baseline_confirmed: false,
                publish_outcome: None,
                reconcile_report: None,
            })
        }
        RecoveryRunPhase::ApplyingFiles => {
            // SQLite never committed (verified above against `sync_recovery_runs`)!
            // Undo ONLY run-owned installed files without touching concurrent files.
            undo_owned_pre_commit_files(db, &journal)?;
            let _ = fs::remove_dir_all(run_abs_dir.join("staged"));
            journal.phase = RecoveryRunPhase::RolledBack;
            journal.last_error =
                Some("restored run-owned pre-commit files after ApplyingFiles crash".into());
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;
            Ok(ResumeRecoveryReport {
                run_id: run_id.to_string(),
                previous_phase,
                final_phase: RecoveryRunPhase::RolledBack,
                restored_from_rollback: true,
                baseline_confirmed: false,
                publish_outcome: None,
                reconcile_report: None,
            })
        }
        RecoveryRunPhase::DbCommitted | RecoveryRunPhase::Publishing => {
            let _ = fs::remove_dir_all(run_abs_dir.join("staged"));
            // If a crash happened right after `tx.commit()` and before post-commit
            // unlink finished, finish unlinking any verified `planned_deleted_book_paths`
            // (checked against live `books.file_path` + verified backup digest!).
            if !journal.planned_deleted_book_paths.is_empty() {
                if let (Some(rb_rel), Some(rb_sha)) = (
                    journal.rollback_rel_dir.as_deref(),
                    journal.rollback_manifest_sha.as_deref(),
                ) {
                    if let Ok((manifest, _)) =
                        verify_rollback_dir_integrity(&db.data_dir.join(rb_rel), rb_sha, run_id)
                    {
                        let backup_digests: BTreeMap<String, Option<(u64, String)>> = manifest
                            .files
                            .iter()
                            .map(|f| (f.target_rel_path.clone(), Some((f.byte_length, f.digest.clone()))))
                            .collect();
                        unlink_deleted_book_files_verified(
                            db,
                            &journal.planned_deleted_book_paths,
                            &backup_digests,
                        );
                    }
                }
            }
            if journal.scenario.is_local_only() {
                // NEVER overwrite `post_commit_db_fingerprint` or
                // `post_commit_files_fingerprint` on local-only resume so any
                // edit made between commit and resume is NEVER absorbed!
                update_run_phase_in_db(db, run_id, RecoveryRunPhase::Completed, None, now)?;
                journal.phase = RecoveryRunPhase::Completed;
                journal.updated_at = now;
                write_journal_atomic(&run_abs_dir, &journal)?;
                return Ok(ResumeRecoveryReport {
                    run_id: run_id.to_string(),
                    previous_phase,
                    final_phase: RecoveryRunPhase::Completed,
                    restored_from_rollback: false,
                    baseline_confirmed: false,
                    publish_outcome: None,
                    reconcile_report: None,
                });
            }

            let dest = DestinationKey::new(
                journal.provider.clone().unwrap_or_default(),
                journal.account_id.clone().unwrap_or_default(),
                LibraryId::parse(journal.library_id.clone().unwrap_or_default())?,
            )?;
            // Handle account mismatch / sign-out BEFORE requiring `Some(provider)`
            // so a signed-out restart with no provider still durably pauses the
            // matching binding locally and persists `Cancelled` on disk FIRST!
            match observed_account_id {
                Some(obs) if obs == dest.account_id => {}
                other => {
                    let err = RecoveryError::AccountChanged {
                        expected: dest.account_id.clone(),
                        observed: other.map(str::to_string),
                    };
                    let reason = err.to_string();
                    journal.phase = RecoveryRunPhase::Cancelled;
                    journal.cancel_dest_status = Some("paused_account_mismatch".to_string());
                    journal.last_error = Some(reason.clone());
                    journal.updated_at = now;
                    let disk_res = write_journal_atomic(&run_abs_dir, &journal);

                    if let Some(epoch) = journal.approved_binding_epoch {
                        let verified_manifest_opt = match (
                            journal.rollback_rel_dir.as_deref(),
                            journal.rollback_manifest_sha.as_deref(),
                        ) {
                            (Some(rb_rel), Some(rb_sha)) => {
                                verify_rollback_dir_integrity(
                                    &db.data_dir.join(rb_rel),
                                    rb_sha,
                                    run_id,
                                )
                                .ok()
                                .map(|(m, _)| m)
                            }
                            _ => None,
                        };
                        let guard_ctx = match (
                            journal.post_commit_db_fingerprint.as_deref(),
                            journal.post_commit_files_fingerprint.as_deref(),
                            verified_manifest_opt.as_ref(),
                        ) {
                            (Some(exp_db), Some(exp_files), Some(manifest)) => {
                                Some(CancelGuardContext::ExactDb {
                                    expected_db_fp: exp_db,
                                    expected_files_fp: exp_files,
                                    manifest,
                                    journal: &journal,
                                })
                            }
                            _ => None,
                        };
                        let new_fp = revoke_binding_and_cancel_run_in_tx(
                            db,
                            run_id,
                            &dest,
                            epoch,
                            "paused_account_mismatch",
                            &reason,
                            guard_ctx,
                            now,
                        )?;
                        if let Some(fp) = new_fp {
                            journal.post_commit_db_fingerprint = Some(fp);
                            if disk_res.is_ok() {
                                write_journal_atomic(&run_abs_dir, &journal)?;
                            }
                        }
                    } else {
                        update_run_phase_in_db(
                            db,
                            run_id,
                            RecoveryRunPhase::Cancelled,
                            Some(&reason),
                            now,
                        )?;
                    }
                    disk_res?;
                    return Err(err);
                }
            }

            let prov = provider.ok_or_else(|| {
                RecoveryError::CorruptState(
                    "resuming a committed v2 recovery run requires provider".to_string(),
                )
            })?;
            let mode = ProtectionMode::parse(&journal.protection_mode)?;
            validate_protection_mode_for_runtime(mode, runtime_mode)?;
            prov.validate_runtime_and_protection_mode(mode, runtime_mode)?;

            // Guard publication resume against cross-destination history
            // contamination BEFORE any provider read, baseline PUT, or reconcile!
            let iso = check_destination_isolation_on(&db.reader(), &dest)?;
            if !iso.safe {
                return Err(RecoveryError::CrossDestinationHistoryConflict {
                    reason: iso.reason.unwrap_or_else(|| {
                        "cross-destination single-library history isolation check failed"
                            .to_string()
                    }),
                });
            }

            // Enforce active destination + exact approved `binding_epoch`:
            // NEVER rebind a disconnected or replaced destination!
            let Some(approved_epoch) = journal.approved_binding_epoch else {
                return Err(RecoveryError::ConsentRevoked {
                    reason: "committed recovery run missing approved_binding_epoch".to_string(),
                });
            };
            let token = match verify_active_binding_matches_epoch(db, &dest, approved_epoch) {
                Ok(tok) => tok,
                Err(err) => {
                    let reason = err.to_string();
                    update_run_phase_in_db(
                        db,
                        run_id,
                        RecoveryRunPhase::Cancelled,
                        Some(&reason),
                        now,
                    )?;
                    journal.phase = RecoveryRunPhase::Cancelled;
                    journal.last_error = Some(reason);
                    journal.updated_at = now;
                    write_journal_atomic(&run_abs_dir, &journal)?;
                    return Err(err);
                }
            };

            // Load expected baseline metadata & bytes (if any), strictly verify
            // persisted baseline bytes against the approved library/ID/key/mode,
            // and verify remote writers + `migrations/` BEFORE sending any PUT!
            let expected_baseline_id = journal
                .baseline_id
                .as_deref()
                .map(Sha256Digest::parse_canonical)
                .transpose()?;
            let expected_baseline_key = journal
                .baseline_object_key
                .as_deref()
                .map(ObjectKey::parse)
                .transpose()?;
            let expected_baseline_bytes: Option<Vec<u8>> =
                if let Some(ref b_id_raw) = journal.baseline_id {
                    let conn = db.reader();
                    let json_opt: Option<String> = conn
                        .query_row(
                            "SELECT baseline_json FROM sync_migration_baselines
                             WHERE library_id = ?1 AND baseline_id = ?2",
                            params![dest.library_id.as_str(), b_id_raw],
                            |r| r.get(0),
                        )
                        .optional()?;
                    json_opt.map(String::into_bytes)
                } else {
                    None
                };

            if journal.will_publish_new_baseline {
                let (Some(exp_id), Some(exp_key), Some(exp_bytes)) = (
                    expected_baseline_id.as_ref(),
                    expected_baseline_key.as_ref(),
                    expected_baseline_bytes.as_deref(),
                ) else {
                    let err = RecoveryError::CorruptState(
                        "persisted migration baseline row or approved key missing for resuming migration run"
                            .to_string(),
                    );
                    let reason = err.to_string();
                    journal.last_error = Some(reason.clone());
                    journal.updated_at = now;
                    let _ = update_run_phase_in_db(db, run_id, previous_phase, Some(&reason), now);
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                    return Err(err);
                };
                let canonical_key =
                    ObjectKey::migration_baseline(dest.library_id.clone(), exp_id.clone());
                let verify_local_baseline = || -> RecoveryResult<()> {
                    if *exp_key != canonical_key {
                        return Err(RecoveryError::CorruptState(format!(
                            "persisted migration baseline key {exp_key} does not match approved library/id key {canonical_key}"
                        )));
                    }
                    let actual_digest = Sha256Digest::from_bytes(exp_bytes);
                    if actual_digest != *exp_id {
                        return Err(RecoveryError::CorruptState(format!(
                            "persisted migration baseline bytes digest {actual_digest} does not match approved baseline_id {exp_id}; refusing PUT and retaining rollback backup"
                        )));
                    }
                    let decoded = decode_migration_baseline(
                        &dest.library_id,
                        runtime_mode,
                        exp_key,
                        exp_bytes,
                    )?;
                    let decoded_mode = decoded.parsed_protection_mode()?;
                    if decoded_mode != mode {
                        return Err(RecoveryError::CorruptState(format!(
                            "persisted migration baseline protection_mode {} does not match approved run mode {}",
                            decoded_mode.as_str(),
                            mode.as_str()
                        )));
                    }
                    Ok(())
                };
                if let Err(err) = verify_local_baseline() {
                    let reason = err.to_string();
                    journal.last_error = Some(reason.clone());
                    journal.updated_at = now;
                    let _ = update_run_phase_in_db(db, run_id, previous_phase, Some(&reason), now);
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                    return Err(err);
                }
            }

            // Wire cooperative cancellation through the existing provider
            // external cancellation guard BEFORE any provider preflight reads
            // (`verify_remote_safe_before_publish`), baseline PUTs, or reconcile!
            if let Some(tok) = cancel {
                tok.check("before_resume_preflight")?;
            }
            let abort_flag = cancel.map(|tok| Arc::clone(&tok.cancelled));
            let cancel_guard = ExternalCancelGuard::attach_optional(prov, abort_flag.clone());
            let prov = &mut *cancel_guard.provider;

            if let Err(err) = verify_remote_safe_before_publish(
                db,
                &dest,
                prov,
                mode,
                runtime_mode,
                journal.scenario,
                journal.will_publish_new_baseline,
                journal.expected_remote_writers_at_preview,
                journal.remote_publish_attempted,
                expected_baseline_id.as_ref(),
                expected_baseline_key.as_ref(),
                expected_baseline_bytes.as_deref(),
                journal.explicit_baseline_selected,
            ) {
                if cancel.is_some_and(|tok| tok.cancelled.load(Ordering::Acquire)) {
                    return Err(RecoveryError::Cancelled {
                        reason: "cancelled during verify_remote_safe_before_publish".to_string(),
                    });
                }
                let reason = err.to_string();
                journal.last_error = Some(reason.clone());
                journal.updated_at = now;
                let _ = update_run_phase_in_db(db, run_id, previous_phase, Some(&reason), now);
                let _ = write_journal_atomic(&run_abs_dir, &journal);
                return Err(err);
            }

            if let Some(tok) = cancel {
                tok.check("after_resume_preflight")?;
            }

            // Check whether the DB & files were STILL unchanged before resume,
            // AND capture the pre-resume non-sync DB fingerprint so finalize
            // can NEVER silently absorb concurrent edits made during resume!
            let pre_resume_guard = match (
                &journal.post_commit_db_fingerprint,
                &journal.rollback_rel_dir,
                &journal.rollback_manifest_sha,
                &journal.post_commit_files_fingerprint,
            ) {
                (Some(exp_db), Some(rb_rel), Some(rb_sha), Some(exp_files)) => {
                    let (live_db, live_non_sync) = {
                        let conn = db.reader();
                        ensure_recovery_schema_ready_on(&conn)?;
                        (
                            compute_rollback_guard_db_fingerprint_on(&conn, Some(run_id))?
                                .as_prefixed_str(),
                            compute_non_sync_db_fingerprint_on(&conn)?,
                        )
                    };
                    if live_db != *exp_db {
                        None
                    } else if let Ok((manifest, _)) =
                        verify_rollback_dir_integrity(&db.data_dir.join(rb_rel), rb_sha, run_id)
                    {
                        let files_ok = compute_rollback_guard_files_fingerprint(
                            &db.data_dir,
                            &manifest,
                            &journal,
                        )
                        .map(|f| f == *exp_files)
                        .unwrap_or(false);
                        if files_ok {
                            Some((live_non_sync, exp_files.clone(), manifest))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };

            if let Some(tok) = cancel {
                tok.check("before_resume_publish")?;
            }

            // Check for unexpected sibling libraries and incomplete discovery
            // BEFORE setting `remote_publish_attempted = true` or sending any
            // baseline PUT or writer publication!
            let lib_prefix = ObjectKey::library_prefix(&token.destination.library_id);
            let mut pre_siblings = prov.discover_sibling_libraries()?;
            pre_siblings.retain(|id| *id != token.destination.library_id);
            pre_siblings.sort();
            pre_siblings.dedup();

            if pre_siblings.is_empty() {
                if let Some(reason) = prov.unresolved_discovery_reason(&lib_prefix) {
                    let err = RecoveryError::CorruptState(format!(
                        "incomplete_discovery ({reason}); publication refused and rollback backup retained"
                    ));
                    let err_str = err.to_string();
                    journal.last_error = Some(err_str.clone());
                    journal.updated_at = now;
                    let _ = update_run_phase_in_db(db, run_id, previous_phase, Some(&err_str), now);
                    let _ = write_journal_atomic(&run_abs_dir, &journal);
                    return Err(err);
                }
            }

            if pre_siblings.is_empty() {
                journal.remote_publish_attempted = true;
            }
            journal.phase = RecoveryRunPhase::Publishing;
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;
            update_run_phase_in_db(db, run_id, RecoveryRunPhase::Publishing, None, now)?;

            // Idempotently ensure the MigrationBaseline object (if established
            // by this run) is uploaded and verify its EXACT confirmed digest & size!
            let mut baseline_confirmed = !journal.will_publish_new_baseline;
            if journal.will_publish_new_baseline && pre_siblings.is_empty() {
                if let Some(tok) = cancel {
                    tok.check("before_resume_baseline_put")?;
                }
                if let (Some(ref key), Some(ref bytes)) =
                    (&expected_baseline_key, &expected_baseline_bytes)
                {
                    let _ = prov.put_immutable(key, bytes)?;
                    if let Some(tok) = cancel {
                        tok.check("after_resume_baseline_put")?;
                    }
                    baseline_confirmed = verify_baseline_confirmed(prov, key, bytes)?;
                } else {
                    return Err(RecoveryError::CorruptState(
                        "persisted migration baseline row missing for resuming migration run"
                            .to_string(),
                    ));
                }
            }

            if let Some(tok) = cancel {
                tok.check("before_resume_reconcile")?;
            }

            let rec_report = reconcile_with_known_siblings(
                db,
                &token,
                runtime_mode,
                prov,
                ReconcileTrigger::Launch,
                &ReconcileOptions {
                    observed_account_id: observed_account_id.map(str::to_string),
                    now_ms: Some(now),
                    force_retry_failed: true,
                    retry_cancelled: false,
                    verify_local_integrity: true,
                    abort_flag,
                },
                &pre_siblings,
            )?;
            drop(cancel_guard);

            if let Some(tok) = cancel {
                tok.check("after_resume_reconcile")?;
            }
            let pub_done = matches!(
                rec_report.publish,
                PublishCycleOutcome::Confirmed { .. } | PublishCycleOutcome::UpToDate { .. }
            );
            let final_phase = if baseline_confirmed && pub_done && rec_report.verified_complete {
                RecoveryRunPhase::Completed
            } else {
                RecoveryRunPhase::Publishing
            };

            let after_res_full_db_fp = capture_rollback_guard_db_fingerprint(db, run_id)?;
            if let Some((pre_non_sync_fp, exp_files_fp, manifest)) = pre_resume_guard {
                if let Some(updated_db_fp) = finalize_v2_phase_and_preserve_guard_in_tx(
                    db,
                    run_id,
                    final_phase,
                    true,
                    &pre_non_sync_fp,
                    &after_res_full_db_fp,
                    &exp_files_fp,
                    &manifest,
                    &journal,
                    now,
                )? {
                    journal.post_commit_db_fingerprint = Some(updated_db_fp);
                }
            } else {
                update_run_phase_in_db(db, run_id, final_phase, None, now)?;
            }
            journal.phase = final_phase;
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;

            Ok(ResumeRecoveryReport {
                run_id: run_id.to_string(),
                previous_phase,
                final_phase,
                restored_from_rollback: false,
                baseline_confirmed,
                publish_outcome: Some(rec_report.publish.clone()),
                reconcile_report: Some(rec_report),
            })
        }
    }
}

/// Cancel an in-progress or pre-commit recovery run cleanly without mutating
/// originals or the active library. Respects authoritative SQLite commit state
/// so an already-committed run is never undone by a stale pre-commit journal.
pub fn cancel_recovery_run(db: &Db, run_id: &str) -> RecoveryResult<RecoveryRunPhase> {
    let now = chrono::Utc::now().timestamp_millis();
    validate_active_library_paths(&db.data_dir)?;
    let run_abs_dir = validate_contained_run_dir(&db.data_dir, run_id)?;
    let mut journal = read_journal(&run_abs_dir)?;
    if journal.run_id != run_id {
        return Err(RecoveryError::CorruptState(
            "journal run_id does not match requested run_id".to_string(),
        ));
    }
    if journal.phase != RecoveryRunPhase::RollingBack {
        reconcile_journal_with_db(db, run_id, &mut journal)?;
    }
    match journal.phase {
        RecoveryRunPhase::Staging | RecoveryRunPhase::RollbackVerified => {
            let _ = fs::remove_dir_all(run_abs_dir.join("staged"));
            journal.phase = RecoveryRunPhase::Cancelled;
            journal.last_error = Some("explicitly cancelled by caller".to_string());
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;
            Ok(RecoveryRunPhase::Cancelled)
        }
        RecoveryRunPhase::ApplyingFiles => {
            undo_owned_pre_commit_files(db, &journal)?;
            let _ = fs::remove_dir_all(run_abs_dir.join("staged"));
            journal.phase = RecoveryRunPhase::RolledBack;
            journal.last_error =
                Some("cancelled during ApplyingFiles and rolled back run-owned files".to_string());
            journal.updated_at = now;
            write_journal_atomic(&run_abs_dir, &journal)?;
            Ok(RecoveryRunPhase::RolledBack)
        }
        other => {
            write_journal_atomic(&run_abs_dir, &journal)?;
            Ok(other)
        }
    }
}

/// Restore the active local library from a verified rollback snapshot,
/// rejecting stale rollbacks if later edits or later recovery runs occurred.
pub fn rollback_recovery_run(db: &Db, run_id: &str) -> RecoveryResult<RollbackReport> {
    rollback_recovery_run_with_hook(db, run_id, None)
}

/// Testable restartable rollback supporting hooks BEFORE and AFTER SQLite
/// restoration (`RollbackBoundary::BeforeDbRestore`,
/// `RollbackBoundary::AfterDbRestoreBeforeFileRestore`).
///
/// Guarantees:
/// - Rejects stale rollbacks before ANY destructive change when ANY table in
///   SQLite (`settings`, `translations`, `books`, `sync_*`, etc.) OR ANY
///   backed-up / run-owned file on disk changed since commit, retaining the
///   verified backup snapshot intact with an actionable next-step message.
/// - Detects whether SQLite restoration actually completed across crashes in
///   `RollingBack`, never deleting installed files while committed DB rows
///   remain.
/// - Rotates `writer_id` + `.sync-install-token` after rolling back a v2 run
///   that attempted remote publication so subsequent edits/rejoins can NEVER
///   reuse published counters or generations.
pub fn rollback_recovery_run_with_hook(
    db: &Db,
    run_id: &str,
    mut boundary_hook: Option<&mut RollbackBoundaryHook<'_>>,
) -> RecoveryResult<RollbackReport> {
    let now = chrono::Utc::now().timestamp_millis();
    validate_active_library_paths(&db.data_dir)?;
    let run_abs_dir = validate_contained_run_dir(&db.data_dir, run_id)?;
    let mut journal = read_journal(&run_abs_dir)?;
    if journal.run_id != run_id {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "journal run_id {:?} does not match requested run_id {:?}",
                journal.run_id, run_id
            ),
        });
    }
    if journal.phase != RecoveryRunPhase::RollingBack {
        reconcile_journal_with_db(db, run_id, &mut journal)?;
    }

    let expected_rb_rel = format!("{RECOVERY_RUNS_REL_DIR}/{run_id}/rollback");
    let rb_rel = journal.rollback_rel_dir.clone().ok_or_else(|| {
        RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "run has no rollback directory".to_string(),
        }
    })?;
    if rb_rel != expected_rb_rel {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "journal rollback_rel_dir {:?} does not match run-local path {:?}",
                rb_rel, expected_rb_rel
            ),
        });
    }
    let expected_manifest_sha = journal.rollback_manifest_sha.clone().ok_or_else(|| {
        RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "run has no rollback manifest digest".to_string(),
        }
    })?;
    let rb_abs = db.data_dir.join(&rb_rel);

    // 1. Verify EVERY digest, manifest.run_id match, absence of unverified
    //    SQLite WAL/journal overlays, and SQLite integrity of the rollback
    //    snapshot BEFORE touching live SQLite or live files, pinning its
    //    verified DB fingerprint!
    let (manifest, expected_backup_db_fp) =
        verify_rollback_dir_integrity(&rb_abs, &expected_manifest_sha, run_id)?;
    let db_backup_abs = rb_abs.join(&manifest.db_backup_rel_path);

    // 2. Check authoritative SQLite state under the DB write mutex so we know
    //    precisely whether SQLite restoration has already happened (e.g. crash
    //    after DB restore) vs has NOT yet happened (fresh rollback OR crash
    //    after writing `RollingBack` and BEFORE SQLite restore!).
    let db_needs_restore = {
        let mut dst_conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;

        let run_row_phase: Option<String> = dst_conn
            .query_row(
                "SELECT phase FROM sync_recovery_runs WHERE run_id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?;

        if journal.phase == RecoveryRunPhase::RollingBack && run_row_phase.is_none() {
            // SQLite was ALREADY restored before a previous crash! Do NOT fail
            // resume on later DB edits — proceed directly to non-clobbering
            // file repair so missing files needed by restored rows are restored
            // without overwriting any user replacements!
            false
        } else {
            // Fresh rollback OR `RollingBack` interrupted BEFORE SQLite restore!
            // Pre-verify BEFORE persisting `RollingBack`. If an interrupted
            // `BeforeDbRestore` rollback is now stale (SQLite still has the
            // original run row, proving restore never started), reset the
            // journal back to its pre-rollback phase so `detect_local_evidence`
            // is never stuck in `RollingBack`!
            if let Err(stale_err) = verify_rollback_not_stale_on_conn(
                &dst_conn,
                &db.data_dir,
                run_id,
                &journal,
                &manifest,
                &rb_rel,
            ) {
                if journal.phase == RecoveryRunPhase::RollingBack {
                    if let Some(ref orig_phase_raw) = run_row_phase {
                        if let Ok(orig_phase) = RecoveryRunPhase::parse(orig_phase_raw) {
                            journal.phase = orig_phase;
                            journal.updated_at = now;
                            let _ = write_journal_atomic(&run_abs_dir, &journal);
                        }
                    }
                }
                return Err(stale_err);
            }

            if journal.phase != RecoveryRunPhase::RollingBack {
                journal.phase = RecoveryRunPhase::RollingBack;
                journal.rollback_db_restored = false;
                journal.updated_at = now;
                write_journal_atomic(&run_abs_dir, &journal)?;
            }

            if let Some(ref mut hook) = boundary_hook {
                if let Err(reason) = hook(RollbackBoundary::BeforeDbRestore, run_id) {
                    return Err(RecoveryError::RollbackInterruptedAtBoundary {
                        boundary: RollbackBoundary::BeforeDbRestore,
                        run_id: run_id.to_string(),
                        reason,
                    });
                }
            }

            // Acquire SQLite's cross-process write lock (`BEGIN IMMEDIATE`)
            // covering BOTH final staleness verification, backup re-validation
            // against the original manifest/fingerprint (blocking any tampering
            // or WAL overlay introduced during `BeforeDbRestore`), AND atomic
            // database restoration with ZERO lock gap!
            let prev_fk: i64 = dst_conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap_or(1);
            dst_conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
            let restore_res = (|| -> RecoveryResult<()> {
                let tx = dst_conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| RecoveryError::RollbackRejectedStale {
                        run_id: run_id.to_string(),
                        reason: format!(
                            "cannot acquire SQLite write lock for rollback (another writer may be active): {e}; verified backup retained at {rb_rel:?}"
                        ),
                    })?;

                // Re-verify ALL SQLite tables + active files while holding the
                // cross-process `BEGIN IMMEDIATE` write lock!
                if let Err(stale_err) = verify_rollback_not_stale_on_conn(
                    &tx,
                    &db.data_dir,
                    run_id,
                    &journal,
                    &manifest,
                    &rb_rel,
                ) {
                    drop(tx);
                    if let Some(ref orig_phase_raw) = run_row_phase {
                        if let Ok(orig_phase) = RecoveryRunPhase::parse(orig_phase_raw) {
                            journal.phase = orig_phase;
                            journal.updated_at = now;
                            let _ = write_journal_atomic(&run_abs_dir, &journal);
                        }
                    }
                    return Err(stale_err);
                }

                // Re-validate the backup directory against the original manifest
                // and pinned `expected_backup_db_fp` (rejecting any modification
                // or WAL/journal overlay added during `BeforeDbRestore`) BEFORE
                // copying or committing!
                let reverify_res =
                    verify_rollback_dir_integrity(&rb_abs, &expected_manifest_sha, run_id)
                        .and_then(|(_, reverified_fp)| {
                        if reverified_fp != expected_backup_db_fp {
                            return Err(RecoveryError::RollbackVerificationFailed {
                                run_id: run_id.to_string(),
                                detail: format!(
                                    "backup DB fingerprint changed before restore: expected {expected_backup_db_fp}, got {reverified_fp}"
                                ),
                            });
                        }
                        restore_all_tables_from_verified_backup_in_tx(
                            &tx,
                            &db_backup_abs,
                            &expected_backup_db_fp,
                            run_id,
                        )
                    });
                if let Err(verify_err) = reverify_res {
                    drop(tx);
                    if let Some(ref orig_phase_raw) = run_row_phase {
                        if let Ok(orig_phase) = RecoveryRunPhase::parse(orig_phase_raw) {
                            journal.phase = orig_phase;
                            journal.updated_at = now;
                            let _ = write_journal_atomic(&run_abs_dir, &journal);
                        }
                    }
                    return Err(verify_err);
                }
                tx.commit()?;
                Ok(())
            })();
            let _ = dst_conn.execute_batch(if prev_fk != 0 {
                "PRAGMA foreign_keys = ON;"
            } else {
                "PRAGMA foreign_keys = OFF;"
            });
            restore_res?;

            let integrity: String =
                dst_conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            if integrity != "ok" {
                return Err(RecoveryError::RollbackVerificationFailed {
                    run_id: run_id.to_string(),
                    detail: format!("restored DB failed integrity_check: {integrity}"),
                });
            }
            true
        }
    };

    if db_needs_restore {
        journal.rollback_db_restored = true;
        journal.updated_at = now;
        write_journal_atomic(&run_abs_dir, &journal)?;

        if let Some(ref mut hook) = boundary_hook {
            if let Err(reason) = hook(RollbackBoundary::AfterDbRestoreBeforeFileRestore, run_id) {
                return Err(RecoveryError::RollbackInterruptedAtBoundary {
                    boundary: RollbackBoundary::AfterDbRestoreBeforeFileRestore,
                    run_id: run_id.to_string(),
                    reason,
                });
            }
        }
    }

    // 3. Repair ONLY verified run-owned file deltas (remove verified run-owned
    //    `owned_installed_files` not referenced by any live book row, restore
    //    ONLY missing run-owned/needed pre-existing files without ever
    //    clobbering replacements!).
    let needs_writer_rotation = journal.remote_publish_attempted;
    let (restored_file_count, removed_new_file_count) = restore_owned_files_for_rollback(
        db,
        &journal,
        &rb_abs,
        &manifest,
        needs_writer_rotation,
    )?;

    // 4. If this v2 run actually attempted remote publication, rotate
    //    `writer_id` and `.sync-install-token` once on the restored DB so
    //    subsequent edits or a later rejoin can NEVER reuse already-published
    //    writer counters or generations!
    if needs_writer_rotation && !journal.rollback_writer_rotated {
        let _ = rotate_writer_identity(db)?;
        journal.rollback_writer_rotated = true;
        journal.updated_at = now;
        write_journal_atomic(&run_abs_dir, &journal)?;
    }

    let _ = fs::remove_dir_all(run_abs_dir.join("staged"));
    journal.phase = RecoveryRunPhase::RolledBack;
    journal.updated_at = now;
    write_journal_atomic(&run_abs_dir, &journal)?;

    Ok(RollbackReport {
        run_id: run_id.to_string(),
        restored_db_digest: Sha256Digest::parse_canonical(&manifest.db_digest)?,
        restored_file_count,
        removed_new_file_count,
    })
}

/// Inspect persisted rows in `sync_recovery_runs` (migration 018).
pub fn load_recovery_runs(db: &Db) -> RecoveryResult<Vec<RecoveryRunRecord>> {
    let conn = db.reader();
    ensure_recovery_schema_ready_on(&conn)?;
    let mut stmt = conn.prepare(
        "SELECT run_id, scenario, phase, provider, account_id, library_id, baseline_id,
                preview_fingerprint, publish_approved, rollback_rel_dir, rollback_manifest_sha,
                last_error, created_at, updated_at
         FROM sync_recovery_runs
         ORDER BY created_at ASC, run_id ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, i64>(13)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (
        run_id,
        scenario_raw,
        phase_raw,
        provider,
        account_id,
        library_id,
        baseline_id,
        fp_raw,
        pub_i64,
        rollback_rel_dir,
        rb_sha_raw,
        last_error,
        created_at,
        updated_at,
    ) in rows
    {
        let mut scenario = RecoveryScenario::parse(&scenario_raw)?;
        if scenario == RecoveryScenario::EmptyDestination {
            if let Ok(run_abs_dir) = validate_contained_run_dir(&db.data_dir, &run_id) {
                if let Ok(journal) = read_journal(&run_abs_dir) {
                    if journal.run_id == run_id
                        && journal.scenario == RecoveryScenario::FreshStartFromMac
                    {
                        scenario = RecoveryScenario::FreshStartFromMac;
                    }
                }
            }
        }
        out.push(RecoveryRunRecord {
            run_id,
            scenario,
            phase: RecoveryRunPhase::parse(&phase_raw)?,
            provider,
            account_id,
            library_id,
            baseline_id,
            preview_fingerprint: Sha256Digest::parse_canonical(&fp_raw)?,
            publish_approved: pub_i64 != 0,
            rollback_rel_dir,
            rollback_manifest_sha: rb_sha_raw
                .map(|s| Sha256Digest::parse_canonical(&s))
                .transpose()?,
            last_error,
            created_at,
            updated_at,
        });
    }
    Ok(out)
}

// -----------------------------------------------------------------------------
// Internal helpers
// -----------------------------------------------------------------------------

fn validate_conflict_decisions(
    preview: &RecoveryPreview,
    decisions: &BTreeMap<String, ConflictDecisionChoice>,
) -> RecoveryResult<()> {
    let mut required_map: BTreeMap<&str, &[ConflictDecisionChoice]> = BTreeMap::new();
    for conflict in &preview.conflicts {
        if conflict.requires_decision {
            required_map.insert(conflict.conflict_id.as_str(), &conflict.allowed_choices);
        }
    }
    // Reject ANY extra or unknown decision key not present in THIS preview!
    for key in decisions.keys() {
        if !required_map.contains_key(key.as_str()) {
            return Err(RecoveryError::InvalidDecision {
                conflict_id: key.clone(),
                detail: "decision references a conflict not present in this verified preview"
                    .to_string(),
            });
        }
    }
    for (conflict_id, allowed_choices) in required_map {
        let Some(&choice) = decisions.get(conflict_id) else {
            return Err(RecoveryError::MissingDecision {
                conflict_id: conflict_id.to_string(),
            });
        };
        if !allowed_choices.contains(&choice) {
            return Err(RecoveryError::InvalidDecision {
                conflict_id: conflict_id.to_string(),
                detail: format!("choice {choice:?} is not allowed for this conflict"),
            });
        }
    }
    Ok(())
}

fn estimate_required_space_bytes(db: &Db, preview: &RecoveryPreview) -> RecoveryResult<u64> {
    let mut total = ROLLBACK_SPACE_MARGIN_BYTES;
    // Current DB + WAL size
    for name in ["quill.db", "quill.db-wal"] {
        if let Ok(meta) = fs::metadata(db.data_dir.join(name)) {
            total = total.saturating_add(meta.len());
        }
    }
    // Existing books to copy into rollback
    let books_dir = db.data_dir.join("books");
    if let Ok(rd) = fs::read_dir(&books_dir) {
        for entry in rd.flatten() {
            if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                if !meta.file_type().is_symlink() && meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    // Newly staged books + covers (2x: staged + installed)
    for asset in &preview.planned_asset_copies {
        let len = match asset {
            PlannedAssetCopy::BookFromLegacy { content_ref, .. }
            | PlannedAssetCopy::CoverFromLegacy { content_ref, .. }
            | PlannedAssetCopy::BookFromRemote { content_ref, .. }
            | PlannedAssetCopy::CoverFromRemote { content_ref, .. } => content_ref.byte_length,
        };
        total = total.saturating_add(len.saturating_mul(2));
    }
    Ok(total)
}

fn stage_planned_assets<P: SyncObjectProvider>(
    staged_dir: &Path,
    planned: &[PlannedAssetCopy],
    legacy_source: Option<&dyn LegacySource>,
    provider: Option<&P>,
    cancel: &CancellationToken,
    copy_failure_hook: &mut Option<&mut CopyFailureHook<'_>>,
) -> RecoveryResult<(Vec<StagedBookArtifact>, Vec<StagedCoverArtifact>)> {
    let books_stage_dir = staged_dir.join("books");
    fs::create_dir_all(&books_stage_dir)?;
    let mut staged_books = Vec::new();
    let mut staged_covers = Vec::new();

    for item in planned {
        cancel.check("staging_assets")?;
        match item {
            PlannedAssetCopy::BookFromLegacy {
                book_id,
                source_rel_path,
                target_rel_path,
                content_ref,
            } => {
                if let Some(ref mut hook) = copy_failure_hook {
                    if let Err(detail) = hook(book_id) {
                        return Err(RecoveryError::StagingCopyFailed {
                            book_id: book_id.clone(),
                            detail,
                        });
                    }
                }
                let src = legacy_source.ok_or_else(|| RecoveryError::StagingCopyFailed {
                    book_id: book_id.clone(),
                    detail: "missing legacy source for book staging".to_string(),
                })?;
                let staged_abs = books_stage_dir.join(format!("book-{}.bin", Uuid::new_v4()));
                match src.copy_asset_to_file(source_rel_path, &staged_abs)? {
                    SourceCopyOutcome::Copied {
                        byte_length,
                        digest,
                    } => {
                        if byte_length != content_ref.byte_length
                            || digest.as_prefixed_str() != content_ref.digest
                        {
                            let _ = fs::remove_file(&staged_abs);
                            return Err(RecoveryError::StagingCopyFailed {
                                book_id: book_id.clone(),
                                detail: format!(
                                    "staged digest/size mismatch: expected {} ({} bytes), got {} ({} bytes)",
                                    content_ref.digest, content_ref.byte_length, digest, byte_length
                                ),
                            });
                        }
                        verify_non_database_staged_file(&staged_abs, &digest)?;
                        staged_books.push(StagedBookArtifact {
                            book_id: book_id.clone(),
                            staged_abs_path: staged_abs,
                            target_rel_path: target_rel_path.clone(),
                            content_ref: content_ref.clone(),
                        });
                    }
                    SourceCopyOutcome::EvictedPlaceholder => {
                        return Err(RecoveryError::UnresolvedOriginals {
                            detail: format!("book {book_id} became evicted during staging"),
                        });
                    }
                    SourceCopyOutcome::Missing => {
                        return Err(RecoveryError::UnresolvedOriginals {
                            detail: format!("book {book_id} missing from legacy source during staging"),
                        });
                    }
                    SourceCopyOutcome::Unavailable { reason } => {
                        return Err(RecoveryError::StagingCopyFailed {
                            book_id: book_id.clone(),
                            detail: reason,
                        });
                    }
                }
            }
            PlannedAssetCopy::CoverFromLegacy {
                book_id,
                source_rel_path,
                inline_bytes,
                content_ref,
            } => {
                let bytes = if let Some(ref rel) = source_rel_path {
                    let src = legacy_source.ok_or_else(|| RecoveryError::StagingCopyFailed {
                        book_id: book_id.clone(),
                        detail: "missing legacy source for cover staging".to_string(),
                    })?;
                    match src.read_bytes(rel)? {
                        SourceReadOutcome::Bytes(b) => b,
                        SourceReadOutcome::EvictedPlaceholder => {
                            return Err(RecoveryError::UnresolvedOriginals {
                                detail: format!("cover for {book_id} evicted during staging"),
                            });
                        }
                        SourceReadOutcome::Missing => {
                            return Err(RecoveryError::UnresolvedOriginals {
                                detail: format!("cover for {book_id} missing during staging"),
                            });
                        }
                        SourceReadOutcome::Unavailable { reason } => {
                            return Err(RecoveryError::StagingCopyFailed {
                                book_id: book_id.clone(),
                                detail: reason,
                            });
                        }
                    }
                } else if let Some(ref b) = inline_bytes {
                    b.clone()
                } else {
                    return Err(RecoveryError::UnresolvedOriginals {
                        detail: format!("cover for {book_id} has no readable source"),
                    });
                };
                let digest = Sha256Digest::from_bytes(&bytes);
                if bytes.len() as u64 != content_ref.byte_length
                    || digest.as_prefixed_str() != content_ref.digest
                {
                    return Err(RecoveryError::StagingCopyFailed {
                        book_id: book_id.clone(),
                        detail: "staged cover digest/size mismatch".to_string(),
                    });
                }
                let sentinel = ObjectKey::blob(
                    LibraryId::parse("verify").expect("static library id"),
                    digest,
                );
                check_blob_payload_allowed(&sentinel, &bytes)?;
                staged_covers.push(StagedCoverArtifact {
                    book_id: book_id.clone(),
                    bytes,
                });
            }
            PlannedAssetCopy::BookFromRemote {
                book_id,
                object_key,
                target_rel_path,
                content_ref,
                format,
            } => {
                if let Some(ref mut hook) = copy_failure_hook {
                    if let Err(detail) = hook(book_id) {
                        return Err(RecoveryError::StagingCopyFailed {
                            book_id: book_id.clone(),
                            detail,
                        });
                    }
                }
                let prov = provider.ok_or_else(|| RecoveryError::StagingCopyFailed {
                    book_id: book_id.clone(),
                    detail: "missing provider for remote book staging".to_string(),
                })?;
                let bytes = prov.get(object_key).map_err(|e| RecoveryError::StagingCopyFailed {
                    book_id: book_id.clone(),
                    detail: format!("failed fetching remote book blob {object_key}: {e}"),
                })?;
                let actual_digest = Sha256Digest::from_bytes(&bytes);
                if bytes.len() as u64 != content_ref.byte_length
                    || actual_digest.as_prefixed_str() != content_ref.digest
                {
                    return Err(RecoveryError::StagingCopyFailed {
                        book_id: book_id.clone(),
                        detail: format!(
                            "remote book blob {object_key} byte/digest mismatch: expected {} ({} bytes), got {} ({} bytes)",
                            content_ref.digest,
                            content_ref.byte_length,
                            actual_digest,
                            bytes.len()
                        ),
                    });
                }
                check_blob_payload_allowed(object_key, &bytes)?;
                verify_readable_book_bytes(&bytes, *format).map_err(|reason| {
                    RecoveryError::StagingCopyFailed {
                        book_id: book_id.clone(),
                        detail: format!("remote book blob failed readability validation: {reason}"),
                    }
                })?;
                let staged_abs = books_stage_dir.join(format!("remote-book-{}.bin", Uuid::new_v4()));
                write_bytes_atomic(&staged_abs, &bytes)?;
                staged_books.push(StagedBookArtifact {
                    book_id: book_id.clone(),
                    staged_abs_path: staged_abs,
                    target_rel_path: target_rel_path.clone(),
                    content_ref: content_ref.clone(),
                });
            }
            PlannedAssetCopy::CoverFromRemote {
                book_id,
                object_key,
                content_ref,
            } => {
                let prov = provider.ok_or_else(|| RecoveryError::StagingCopyFailed {
                    book_id: book_id.clone(),
                    detail: "missing provider for remote cover staging".to_string(),
                })?;
                let bytes = prov.get(object_key).map_err(|e| RecoveryError::StagingCopyFailed {
                    book_id: book_id.clone(),
                    detail: format!("failed fetching remote cover blob {object_key}: {e}"),
                })?;
                let actual_digest = Sha256Digest::from_bytes(&bytes);
                if bytes.len() as u64 != content_ref.byte_length
                    || actual_digest.as_prefixed_str() != content_ref.digest
                {
                    return Err(RecoveryError::StagingCopyFailed {
                        book_id: book_id.clone(),
                        detail: format!(
                            "remote cover blob {object_key} byte/digest mismatch: expected {} ({} bytes), got {} ({} bytes)",
                            content_ref.digest,
                            content_ref.byte_length,
                            actual_digest,
                            bytes.len()
                        ),
                    });
                }
                check_blob_payload_allowed(object_key, &bytes)?;
                verify_readable_cover_bytes(&bytes).map_err(|reason| {
                    RecoveryError::StagingCopyFailed {
                        book_id: book_id.clone(),
                        detail: format!(
                            "remote cover blob failed image readability validation: {reason}"
                        ),
                    }
                })?;
                staged_covers.push(StagedCoverArtifact {
                    book_id: book_id.clone(),
                    bytes,
                });
            }
        }
    }

    Ok((staged_books, staged_covers))
}

fn verify_non_database_staged_file(path: &Path, digest: &Sha256Digest) -> RecoveryResult<()> {
    let mut f = File::open(path)?;
    let mut header = [0u8; 32];
    let n = f.read(&mut header)?;
    let sentinel = ObjectKey::blob(
        LibraryId::parse("verify").expect("static library id"),
        digest.clone(),
    );
    check_blob_payload_allowed(&sentinel, &header[..n])?;
    Ok(())
}

fn create_and_verify_rollback_copy(
    db: &Db,
    run_id: &str,
    rollback_abs_dir: &Path,
    now: i64,
) -> RecoveryResult<(RollbackManifest, Sha256Digest)> {
    let files_dir = rollback_abs_dir.join("files");
    fs::create_dir_all(&files_dir)?;

    // 1. Consistent online SQLite backup capturing WAL state cleanly.
    let db_backup_rel = "quill.db".to_string();
    let db_backup_abs = rollback_abs_dir.join(&db_backup_rel);
    {
        let src_conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let mut dst_conn = Connection::open(&db_backup_abs)?;
        {
            let backup = Backup::new(&src_conn, &mut dst_conn)?;
            backup.run_to_completion(256, Duration::from_millis(5), None)?;
        }
        // Convert the backup copy out of WAL mode so it is a pure single-file
        // snapshot that never creates `-wal`/`-shm` sidecars on read-only open.
        dst_conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
        let integrity: String = dst_conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            return Err(RecoveryError::RollbackVerificationFailed {
                run_id: run_id.to_string(),
                detail: format!("rollback DB integrity_check failed: {integrity}"),
            });
        }
    }
    let (db_byte_length, db_digest) = stream_hash_file(&db_backup_abs)?;

    // 2. Copy every existing file under `books/` + local identity/settings files.
    let mut files = Vec::new();
    let mut pre_existing_book_paths = Vec::new();
    let books_dir = db.data_dir.join("books");
    if books_dir.exists() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&books_dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        entries.sort();
        for path in entries {
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let target_rel = format!("books/{name}");
            let backup_rel = format!("files/book-{}.bin", files.len());
            let backup_abs = rollback_abs_dir.join(&backup_rel);
            let (len, digest) = stream_copy_and_hash(&path, &backup_abs)?;
            pre_existing_book_paths.push(target_rel.clone());
            files.push(RollbackFileEntry {
                target_rel_path: target_rel,
                backup_rel_path: backup_rel,
                byte_length: len,
                digest: digest.as_prefixed_str(),
            });
        }
    }

    let mut backup_optional_meta =
        |rel: &str| -> RecoveryResult<bool> {
            let abs = db.data_dir.join(rel);
            match fs::symlink_metadata(&abs) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                    let backup_rel = format!("files/meta-{}.bin", files.len());
                    let backup_abs = rollback_abs_dir.join(&backup_rel);
                    let (len, digest) = stream_copy_and_hash(&abs, &backup_abs)?;
                    files.push(RollbackFileEntry {
                        target_rel_path: rel.to_string(),
                        backup_rel_path: backup_rel,
                        byte_length: len,
                        digest: digest.as_prefixed_str(),
                    });
                    Ok(true)
                }
                _ => Ok(false),
            }
        };

    let had_device_json = backup_optional_meta("device.json")?;
    let had_install_token = backup_optional_meta(crate::sync::identity::INSTALL_TOKEN_FILE)?;
    let had_icloud_setting = backup_optional_meta(super::LEGACY_SETTINGS_FILE)?;

    let manifest = RollbackManifest {
        run_id: run_id.to_string(),
        created_at: now,
        db_backup_rel_path: db_backup_rel,
        db_byte_length,
        db_digest: db_digest.as_prefixed_str(),
        files,
        pre_existing_book_paths,
        had_device_json,
        had_install_token,
        had_icloud_setting,
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| RecoveryError::CorruptState(format!("encode rollback manifest: {e}")))?;
    let manifest_sha = Sha256Digest::from_bytes(&manifest_bytes);
    write_bytes_atomic(&rollback_abs_dir.join("manifest.json"), &manifest_bytes)?;

    // Self-verify the written rollback snapshot from disk before returning!
    let _ = verify_rollback_dir_integrity(
        rollback_abs_dir,
        &manifest_sha.as_prefixed_str(),
        run_id,
    )?;

    Ok((manifest, manifest_sha))
}

fn verify_rollback_dir_integrity(
    rollback_abs_dir: &Path,
    expected_manifest_sha: &str,
    expected_run_id: &str,
) -> RecoveryResult<(RollbackManifest, Sha256Digest)> {
    let manifest_path = rollback_abs_dir.join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path).map_err(|e| {
        RecoveryError::RollbackVerificationFailed {
            run_id: expected_run_id.to_string(),
            detail: format!("failed to read rollback manifest: {e}"),
        }
    })?;
    let actual_manifest_sha = Sha256Digest::from_bytes(&manifest_bytes).as_prefixed_str();
    if actual_manifest_sha != expected_manifest_sha {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: expected_run_id.to_string(),
            detail: format!(
                "rollback manifest digest mismatch: expected {expected_manifest_sha}, got {actual_manifest_sha}"
            ),
        });
    }
    let manifest: RollbackManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
        RecoveryError::RollbackVerificationFailed {
            run_id: expected_run_id.to_string(),
            detail: format!("malformed rollback manifest: {e}"),
        }
    })?;
    if manifest.run_id != expected_run_id {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: expected_run_id.to_string(),
            detail: format!(
                "rollback manifest run_id {:?} does not match expected run_id {:?}",
                manifest.run_id, expected_run_id
            ),
        });
    }

    // Verify rollback SQLite DB digest + absence of unverified WAL/SHM/journal
    // overlays + integrity_check.
    let db_abs = rollback_abs_dir.join(&manifest.db_backup_rel_path);
    for sidecar_suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{}", db_abs.display(), sidecar_suffix));
        if fs::symlink_metadata(&sidecar).is_ok() {
            return Err(RecoveryError::RollbackVerificationFailed {
                run_id: manifest.run_id.clone(),
                detail: format!(
                    "unverified SQLite sidecar overlay present in rollback backup: {}",
                    sidecar.display()
                ),
            });
        }
    }
    let (db_len, db_digest) = stream_hash_file(&db_abs).map_err(|e| {
        RecoveryError::RollbackVerificationFailed {
            run_id: manifest.run_id.clone(),
            detail: format!("rollback DB unreadable: {e}"),
        }
    })?;
    if db_len != manifest.db_byte_length || db_digest.as_prefixed_str() != manifest.db_digest {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: manifest.run_id.clone(),
            detail: "rollback DB digest/size mismatch".to_string(),
        });
    }
    let conn = Connection::open_with_flags(&db_abs, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: manifest.run_id.clone(),
            detail: format!("rollback DB failed integrity_check: {integrity}"),
        });
    }
    let backup_db_fp = compute_rollback_guard_db_fingerprint_on(&conn, None)?;

    // Verify every backed-up file digest & size.
    for entry in &manifest.files {
        let backup_abs = rollback_abs_dir.join(&entry.backup_rel_path);
        let (len, digest) = stream_hash_file(&backup_abs).map_err(|e| {
            RecoveryError::RollbackVerificationFailed {
                run_id: manifest.run_id.clone(),
                detail: format!("rollback file {} unreadable: {e}", entry.target_rel_path),
            }
        })?;
        if len != entry.byte_length || digest.as_prefixed_str() != entry.digest {
            return Err(RecoveryError::RollbackVerificationFailed {
                run_id: manifest.run_id.clone(),
                detail: format!("rollback file {} digest/size mismatch", entry.target_rel_path),
            });
        }
    }

    Ok((manifest, backup_db_fp))
}

/// Atomically restore EVERY non-`sqlite_%` table from a verified read-only
/// backup SQLite file inside an already-open `BEGIN IMMEDIATE` transaction
/// holding SQLite's cross-process write lock, verifying BOTH source and restored
/// SQLite contents against the pinned pre-hook `expected_backup_fp` before commit!
fn restore_all_tables_from_verified_backup_in_tx(
    tx: &rusqlite::Transaction<'_>,
    backup_db_path: &Path,
    expected_backup_fp: &Sha256Digest,
    run_id: &str,
) -> RecoveryResult<()> {
    for sidecar_suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{}", backup_db_path.display(), sidecar_suffix));
        if fs::symlink_metadata(&sidecar).is_ok() {
            return Err(RecoveryError::RollbackVerificationFailed {
                run_id: run_id.to_string(),
                detail: format!(
                    "unverified SQLite sidecar overlay appeared before restore: {}",
                    sidecar.display()
                ),
            });
        }
    }
    let src_conn = Connection::open_with_flags(
        backup_db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let src_fp = compute_rollback_guard_db_fingerprint_on(&src_conn, None)?;
    if src_fp != *expected_backup_fp {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "backup SQLite contents diverged from pinned verified snapshot: expected {expected_backup_fp}, got {src_fp}"
            ),
        });
    }

    let list_tables = |conn: &Connection| -> RecoveryResult<Vec<String>> {
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name ASC",
        )?;
        let out = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(out)
    };
    let list_cols = |conn: &Connection, table: &str| -> RecoveryResult<Vec<String>> {
        let escaped = table.replace('"', "\"\"");
        let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{escaped}\")"))?;
        let out = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(out)
    };

    let dst_tables = list_tables(tx)?;
    let src_tables = list_tables(&src_conn)?;
    if dst_tables != src_tables {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: "live database table list differs from rollback backup schema".to_string(),
        });
    }

    for table in &src_tables {
        let src_cols = list_cols(&src_conn, table)?;
        let dst_cols = list_cols(tx, table)?;
        if src_cols != dst_cols {
            return Err(RecoveryError::RollbackVerificationFailed {
                run_id: run_id.to_string(),
                detail: format!("table {table:?} columns differ from rollback backup schema"),
            });
        }
    }

    for table in &dst_tables {
        let escaped = table.replace('"', "\"\"");
        tx.execute(&format!("DELETE FROM \"{escaped}\""), [])?;
    }

    for table in &src_tables {
        let cols = list_cols(&src_conn, table)?;
        if cols.is_empty() {
            continue;
        }
        let escaped = table.replace('"', "\"\"");
        let quoted_cols: Vec<String> = cols
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect();
        let col_list = quoted_cols.join(", ");
        let placeholders = (1..=cols.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let select_sql = format!("SELECT {col_list} FROM \"{escaped}\" ORDER BY rowid ASC");
        let insert_sql = format!("INSERT INTO \"{escaped}\" ({col_list}) VALUES ({placeholders})");

        let mut src_stmt = src_conn.prepare(&select_sql)?;
        let mut dst_stmt = tx.prepare(&insert_sql)?;
        let mut rows = src_stmt.query([])?;
        while let Some(row) = rows.next()? {
            let mut vals = Vec::with_capacity(cols.len());
            for i in 0..cols.len() {
                vals.push(row.get::<_, rusqlite::types::Value>(i)?);
            }
            dst_stmt.execute(rusqlite::params_from_iter(vals.iter()))?;
        }
    }

    let restored_fp = compute_rollback_guard_db_fingerprint_on(tx, None)?;
    if restored_fp != *expected_backup_fp {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "restored SQLite fingerprint mismatch: expected {expected_backup_fp}, got {restored_fp}"
            ),
        });
    }
    Ok(())
}

fn ensure_disk_journal_not_cancelled(run_abs_dir: &Path) -> RecoveryResult<()> {
    let disk_journal = read_journal(run_abs_dir)?;
    if matches!(
        disk_journal.phase,
        RecoveryRunPhase::Cancelled | RecoveryRunPhase::RolledBack
    ) {
        return Err(RecoveryError::Cancelled {
            reason: disk_journal
                .last_error
                .unwrap_or_else(|| "recovery run was cancelled on disk".to_string()),
        });
    }
    Ok(())
}

fn install_file_no_clobber(tmp_dest: &Path, target_abs: &Path) -> std::io::Result<()> {
    match fs::hard_link(tmp_dest, target_abs) {
        Ok(()) => {
            let _ = fs::remove_file(tmp_dest);
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(err),
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            let mut input = File::open(tmp_dest)?;
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target_abs)?;
            let mut buf = vec![0u8; STREAM_BUF_BYTES];
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n])?;
            }
            output.sync_all()?;
            let _ = fs::remove_file(tmp_dest);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn undo_owned_pre_commit_files(db: &Db, journal: &RecoveryJournal) -> RecoveryResult<usize> {
    // Validate active root & parent directories AND query live `books.file_path`
    // references BEFORE touching or deleting ANY path so:
    // 1. Swapping `books/` to a symlink pointing at a legacy source can never
    //    delete an original file during error cleanup, AND
    // 2. A file adopted by a concurrently committed row or a later recovery run
    //    is NEVER unlinked by an earlier run's undo, resume, or cancel!
    validate_active_library_paths(&db.data_dir)?;
    let live_canonical_paths = live_book_canonical_paths(db)?;
    let mut removed = 0usize;
    for owned in &journal.owned_installed_files {
        if !is_safe_book_rel_path(&owned.rel_path) {
            continue;
        }
        if live_canonical_paths.contains(&canonical_rel_path_key(&owned.rel_path)) {
            continue;
        }
        ensure_no_symlink_components_under(&db.data_dir, &owned.rel_path)?;
        let abs = db.data_dir.join(&owned.rel_path);
        match fs::symlink_metadata(&abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                let (len, digest) = stream_hash_file(&abs)?;
                if len == owned.byte_length && digest.as_prefixed_str() == owned.digest {
                    fs::remove_file(&abs)?;
                    removed += 1;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(RecoveryError::Io(e)),
        }
    }
    Ok(removed)
}

fn live_book_canonical_paths(db: &Db) -> RecoveryResult<BTreeSet<String>> {
    let conn = db.reader();
    let mut stmt = conn.prepare("SELECT file_path FROM books")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut set = BTreeSet::new();
    for row in rows {
        set.insert(canonical_rel_path_key(&row?));
    }
    Ok(set)
}

fn restore_owned_files_for_rollback(
    db: &Db,
    journal: &RecoveryJournal,
    rollback_abs_dir: &Path,
    manifest: &RollbackManifest,
    skip_install_token_restore: bool,
) -> RecoveryResult<(usize, usize)> {
    validate_active_library_paths(&db.data_dir)?;
    let live_canonical_paths = live_book_canonical_paths(db)?;
    let pre_existing_keys: BTreeSet<String> = manifest
        .pre_existing_book_paths
        .iter()
        .map(|p| canonical_rel_path_key(p))
        .collect();
    let run_deleted_keys: BTreeSet<String> = journal
        .owned_deleted_book_paths
        .iter()
        .chain(journal.planned_deleted_book_paths.iter())
        .map(|p| canonical_rel_path_key(p))
        .collect();

    // 1. Remove ONLY verified run-owned newly installed book files that are NOT
    //    referenced by any live book row. Never scan `books/` or delete
    //    unrelated or replaced files.
    let mut removed_new = 0usize;
    for owned in &journal.owned_installed_files {
        let canon = canonical_rel_path_key(&owned.rel_path);
        if pre_existing_keys.contains(&canon) || live_canonical_paths.contains(&canon) {
            continue;
        }
        if !is_safe_book_rel_path(&owned.rel_path) {
            continue;
        }
        ensure_no_symlink_components_under(&db.data_dir, &owned.rel_path)?;
        let abs = db.data_dir.join(&owned.rel_path);
        match fs::symlink_metadata(&abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                let (len, digest) = stream_hash_file(&abs)?;
                if len == owned.byte_length && digest.as_prefixed_str() == owned.digest {
                    fs::remove_file(&abs)?;
                    removed_new += 1;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(RecoveryError::Io(e)),
        }
    }

    // 2. Restore ONLY MISSING pre-existing files from the verified rollback
    //    manifest (using no-clobber installation so an existing or user-replaced
    //    file on disk is NEVER overwritten!).
    let mut restored_count = 0usize;
    for entry in &manifest.files {
        if skip_install_token_restore
            && entry.target_rel_path == crate::sync::identity::INSTALL_TOKEN_FILE
        {
            continue;
        }
        ensure_no_symlink_components_under(&db.data_dir, &entry.target_rel_path)?;
        let canon = canonical_rel_path_key(&entry.target_rel_path);
        let is_meta_file = matches!(
            entry.target_rel_path.as_str(),
            "device.json" | crate::sync::identity::INSTALL_TOKEN_FILE | super::LEGACY_SETTINGS_FILE
        );
        let backup_abs = rollback_abs_dir.join(&entry.backup_rel_path);
        let target_abs = db.data_dir.join(&entry.target_rel_path);
        match fs::symlink_metadata(&target_abs) {
            Ok(_) => {
                // File already exists on disk (either untouched by this run or
                // replaced externally after DB restore): NEVER clobber it!
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Restore only if deleted by this run, needed by a restored live
                // book row, or a missing local identity/settings metadata file.
                if !is_meta_file
                    && !run_deleted_keys.contains(&canon)
                    && !live_canonical_paths.contains(&canon)
                {
                    continue;
                }
                if let Some(parent) = target_abs.parent() {
                    fs::create_dir_all(parent)?;
                }
                let tmp_abs = target_abs.with_extension(format!("rb-{}.tmp", Uuid::new_v4()));
                copy_and_verify_file(&backup_abs, &tmp_abs, &entry.digest, entry.byte_length)?;
                match install_file_no_clobber(&tmp_abs, &target_abs) {
                    Ok(()) => {
                        restored_count += 1;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let _ = fs::remove_file(&tmp_abs);
                    }
                    Err(err) => {
                        let _ = fs::remove_file(&tmp_abs);
                        return Err(RecoveryError::Io(err));
                    }
                }
            }
            Err(e) => return Err(RecoveryError::Io(e)),
        }
    }

    // 3. Remove `.sync-install-token` ONLY if this v2 run created it and writer
    //    rotation is not replacing it.
    if !skip_install_token_restore && !manifest.had_install_token && !journal.scenario.is_local_only() {
        ensure_no_symlink_components_under(&db.data_dir, crate::sync::identity::INSTALL_TOKEN_FILE)?;
        let token_abs = db.data_dir.join(crate::sync::identity::INSTALL_TOKEN_FILE);
        if token_abs.exists() {
            fs::remove_file(&token_abs)?;
            removed_new += 1;
        }
    }

    Ok((restored_count, removed_new))
}

fn verify_live_account_matches(
    dest: &DestinationKey,
    request_observed: Option<&str>,
    account_observer: Option<&dyn AccountIdentityObserver>,
) -> RecoveryResult<()> {
    let live_observed = match account_observer {
        Some(obs) => obs.current_account_id(&dest.provider)?,
        None => {
            return Err(RecoveryError::AccountChanged {
                expected: dest.account_id.clone(),
                observed: None,
            });
        }
    };
    if live_observed.as_deref() != Some(dest.account_id.as_str()) {
        return Err(RecoveryError::AccountChanged {
            expected: dest.account_id.clone(),
            observed: live_observed,
        });
    }
    if request_observed != Some(dest.account_id.as_str()) {
        return Err(RecoveryError::AccountChanged {
            expected: dest.account_id.clone(),
            observed: request_observed.map(str::to_string),
        });
    }
    Ok(())
}

fn verify_active_binding_matches_epoch(
    db: &Db,
    dest: &DestinationKey,
    approved_epoch: u64,
) -> RecoveryResult<BindingToken> {
    match load_destination(db, dest)? {
        Some(dest_rec)
            if dest_rec.is_active
                && dest_rec.status == crate::sync::publish::DestinationStatus::Active
                && dest_rec.binding_epoch == approved_epoch =>
        {
            Ok(BindingToken {
                destination: dest.clone(),
                binding_epoch: dest_rec.binding_epoch,
            })
        }
        other => Err(RecoveryError::ConsentRevoked {
            reason: format!(
                "destination binding disconnected, paused, or epoch changed (approved={}, current={:?})",
                approved_epoch,
                other.map(|d| (d.status, d.is_active, d.binding_epoch))
            ),
        }),
    }
}

fn snapshot_pre_install_file_digests(
    data_dir: &Path,
) -> RecoveryResult<BTreeMap<String, Option<(u64, String)>>> {
    let mut map = BTreeMap::new();
    let books_dir = data_dir.join("books");
    if books_dir.exists() {
        for entry in fs::read_dir(&books_dir)?.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let rel = format!("books/{name}");
            let (len, digest) = stream_hash_file(&path)?;
            map.insert(rel, Some((len, digest.as_prefixed_str())));
        }
    }
    for rel in [
        "device.json",
        crate::sync::identity::INSTALL_TOKEN_FILE,
        super::LEGACY_SETTINGS_FILE,
    ] {
        let abs = data_dir.join(rel);
        match fs::symlink_metadata(&abs) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                let (len, digest) = stream_hash_file(&abs)?;
                map.insert(rel.to_string(), Some((len, digest.as_prefixed_str())));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                map.insert(rel.to_string(), None);
            }
            _ => {}
        }
    }
    Ok(map)
}

fn verify_installed_books_and_pre_existing_files_unchanged(
    data_dir: &Path,
    staged_books: &[StagedBookArtifact],
    pre_install_file_digests: &BTreeMap<String, Option<(u64, String)>>,
) -> RecoveryResult<()> {
    for sb in staged_books {
        let abs = data_dir.join(&sb.target_rel_path);
        let meta = fs::symlink_metadata(&abs).map_err(|_| RecoveryError::StalePreview {
            reason: format!(
                "installed book file {} disappeared before SQLite commit",
                sb.target_rel_path
            ),
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(RecoveryError::StalePreview {
                reason: format!(
                    "installed book file {} became symlink/non-regular before SQLite commit",
                    sb.target_rel_path
                ),
            });
        }
        let (len, dig) = stream_hash_file(&abs)?;
        if len != sb.content_ref.byte_length || dig.as_prefixed_str() != sb.content_ref.digest {
            return Err(RecoveryError::StalePreview {
                reason: format!(
                    "installed book file {} was modified before SQLite commit",
                    sb.target_rel_path
                ),
            });
        }
    }

    for (rel, expected_opt) in pre_install_file_digests {
        let abs = data_dir.join(rel);
        match expected_opt {
            Some((exp_len, exp_dig)) => {
                let meta = fs::symlink_metadata(&abs).map_err(|_| RecoveryError::StalePreview {
                    reason: format!("pre-existing file {rel} disappeared before SQLite commit"),
                })?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(RecoveryError::StalePreview {
                        reason: format!(
                            "pre-existing file {rel} became symlink/non-regular before SQLite commit"
                        ),
                    });
                }
                let (len, dig) = stream_hash_file(&abs)?;
                if len != *exp_len || dig.as_prefixed_str() != *exp_dig {
                    return Err(RecoveryError::StalePreview {
                        reason: format!("pre-existing file {rel} changed before SQLite commit"),
                    });
                }
            }
            None => {
                if abs.exists() {
                    return Err(RecoveryError::StalePreview {
                        reason: format!(
                            "identity/config file {rel} appeared concurrently before SQLite commit"
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}

fn unlink_deleted_book_files_verified(
    db: &Db,
    deleted_book_files: &[String],
    pre_install_file_digests: &BTreeMap<String, Option<(u64, String)>>,
) {
    if deleted_book_files.is_empty() || validate_active_library_paths(&db.data_dir).is_err() {
        return;
    }
    // Fail-closed live canonical path check matching `reconcile/project.rs`:
    // NEVER unlink a file still referenced by ANY surviving row in `books`,
    // even if its digest matches the deleted row's pre-install file!
    let Ok(live_canonical_paths) = live_book_canonical_paths(db) else {
        return;
    };
    let pre_by_canon: BTreeMap<String, &(u64, String)> = pre_install_file_digests
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|d| (canonical_rel_path_key(k), d)))
        .collect();
    for rel in deleted_book_files {
        if !is_safe_book_rel_path(rel) {
            continue;
        }
        let canon = canonical_rel_path_key(rel);
        if live_canonical_paths.contains(&canon) {
            continue;
        }
        if ensure_no_symlink_components_under(&db.data_dir, rel).is_err() {
            continue;
        }
        let Some(&(exp_len, ref exp_dig)) = pre_by_canon.get(&canon) else {
            continue;
        };
        let abs = db.data_dir.join(rel);
        let Ok(meta) = fs::symlink_metadata(&abs) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if let Ok((len, dig)) = stream_hash_file(&abs) {
            if len == *exp_len && dig.as_prefixed_str() == *exp_dig {
                let _ = fs::remove_file(&abs);
            }
        }
    }
}

fn compute_rollback_guard_files_fingerprint(
    data_dir: &Path,
    manifest: &RollbackManifest,
    journal: &RecoveryJournal,
) -> RecoveryResult<String> {
    let empty = BTreeSet::new();
    compute_rollback_guard_files_fingerprint_with_unlinks(data_dir, manifest, journal, &empty)
}

fn compute_rollback_guard_files_fingerprint_with_unlinks(
    data_dir: &Path,
    manifest: &RollbackManifest,
    journal: &RecoveryJournal,
    planned_unlinks_canon: &BTreeSet<String>,
) -> RecoveryResult<String> {
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for entry in &manifest.files {
        paths.insert(entry.target_rel_path.clone());
    }
    for owned in &journal.owned_installed_files {
        paths.insert(owned.rel_path.clone());
    }
    for rel in [
        "device.json",
        crate::sync::identity::INSTALL_TOKEN_FILE,
        super::LEGACY_SETTINGS_FILE,
    ] {
        paths.insert(rel.to_string());
    }

    let mut hasher = Sha256::new();
    for rel in paths {
        hasher.update(b"F:");
        hasher.update(rel.as_bytes());
        hasher.update(b"\x00");
        if planned_unlinks_canon.contains(&canonical_rel_path_key(&rel)) {
            hasher.update(b"M");
            continue;
        }
        let abs = data_dir.join(&rel);
        match fs::symlink_metadata(&abs) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                let (len, dig) = stream_hash_file(&abs)?;
                hasher.update(b"P:");
                hasher.update(len.to_be_bytes());
                hasher.update(dig.as_bytes());
            }
            Ok(_) => {
                hasher.update(b"S");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"M");
            }
            Err(e) => return Err(RecoveryError::Io(e)),
        }
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("sha256:{hex}"))
}

fn reconcile_journal_with_db(
    db: &Db,
    run_id: &str,
    journal: &mut RecoveryJournal,
) -> RecoveryResult<()> {
    if journal.run_id != run_id {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "on-disk journal run_id {:?} does not match requested run_id {:?}",
                journal.run_id, run_id
            ),
        });
    }
    let conn = db.reader();
    ensure_recovery_schema_ready_on(&conn)?;
    struct DbRunRow {
        phase_raw: String,
        epoch_opt: Option<i64>,
        fp_opt: Option<String>,
        files_fp_opt: Option<String>,
        rb_rel_opt: Option<String>,
        rb_sha_opt: Option<String>,
        err_opt: Option<String>,
        db_updated_at: i64,
    }
    let row: Option<DbRunRow> = conn
        .query_row(
            "SELECT phase, approved_binding_epoch, post_commit_db_fingerprint,
                    post_commit_files_fingerprint, rollback_rel_dir, rollback_manifest_sha,
                    last_error, updated_at
             FROM sync_recovery_runs
             WHERE run_id = ?1",
            params![run_id],
            |r| {
                Ok(DbRunRow {
                    phase_raw: r.get(0)?,
                    epoch_opt: r.get(1)?,
                    fp_opt: r.get(2)?,
                    files_fp_opt: r.get(3)?,
                    rb_rel_opt: r.get(4)?,
                    rb_sha_opt: r.get(5)?,
                    err_opt: r.get(6)?,
                    db_updated_at: r.get(7)?,
                })
            },
        )
        .optional()?;
    if let Some(DbRunRow {
        phase_raw,
        epoch_opt,
        fp_opt,
        files_fp_opt,
        rb_rel_opt,
        rb_sha_opt,
        err_opt,
        db_updated_at,
    }) = row
    {
        if let Some(ref db_rb_rel) = rb_rel_opt {
            if let Some(ref j_rb_rel) = journal.rollback_rel_dir {
                if j_rb_rel != db_rb_rel {
                    return Err(RecoveryError::RollbackVerificationFailed {
                        run_id: run_id.to_string(),
                        detail: format!(
                            "journal rollback_rel_dir {:?} disagrees with SQLite {:?}",
                            j_rb_rel, db_rb_rel
                        ),
                    });
                }
            } else {
                journal.rollback_rel_dir = Some(db_rb_rel.clone());
            }
        }
        if let Some(ref db_rb_sha) = rb_sha_opt {
            if let Some(ref j_rb_sha) = journal.rollback_manifest_sha {
                if j_rb_sha != db_rb_sha {
                    return Err(RecoveryError::RollbackVerificationFailed {
                        run_id: run_id.to_string(),
                        detail: format!(
                            "journal rollback_manifest_sha {:?} disagrees with SQLite {:?}",
                            j_rb_sha, db_rb_sha
                        ),
                    });
                }
            } else {
                journal.rollback_manifest_sha = Some(db_rb_sha.clone());
            }
        }
        let db_phase = RecoveryRunPhase::parse(&phase_raw)?;
        // Keep an explicit disk cancellation authoritative over a pre-publish
        // `DbCommitted` or `Publishing` row so a transient failure during
        // SQLite revocation can NEVER revert a cancelled run to publishable!
        if !(journal.phase == RecoveryRunPhase::Cancelled
            && matches!(
                db_phase,
                RecoveryRunPhase::DbCommitted | RecoveryRunPhase::Publishing
            ))
        {
            journal.phase = db_phase;
        }
        if let Some(ep) = epoch_opt {
            journal.approved_binding_epoch = Some(
                u64::try_from(ep)
                    .map_err(|_| RecoveryError::CorruptState("negative approved_binding_epoch".into()))?,
            );
        }
        if let Some(fp) = fp_opt {
            journal.post_commit_db_fingerprint = Some(fp);
        }
        if let Some(ffp) = files_fp_opt {
            journal.post_commit_files_fingerprint = Some(ffp);
        }
        if let Some(err) = err_opt {
            if journal.phase != RecoveryRunPhase::Cancelled {
                journal.last_error = Some(err);
            }
        }
        journal.updated_at = journal.updated_at.max(db_updated_at);
    }
    Ok(())
}

fn verify_rollback_not_stale_on_conn(
    conn: &Connection,
    data_dir: &Path,
    run_id: &str,
    journal: &RecoveryJournal,
    manifest: &RollbackManifest,
    rb_rel: &str,
) -> RecoveryResult<()> {
    if journal.run_id != run_id || manifest.run_id != run_id {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "rollback identity mismatch (requested={run_id:?}, journal={:?}, manifest={:?})",
                journal.run_id, manifest.run_id
            ),
        });
    }
    let expected_rb_rel = format!("{RECOVERY_RUNS_REL_DIR}/{run_id}/rollback");
    if rb_rel != expected_rb_rel {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "rollback path {:?} does not match run-local path {:?}",
                rb_rel, expected_rb_rel
            ),
        });
    }
    if !matches!(
        journal.phase,
        RecoveryRunPhase::DbCommitted
            | RecoveryRunPhase::Publishing
            | RecoveryRunPhase::Completed
            | RecoveryRunPhase::Cancelled
            | RecoveryRunPhase::RollingBack
    ) {
        return Err(RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "run is in phase {:?}, not eligible for rollback; verified backup retained at {rb_rel:?}",
                journal.phase
            ),
        });
    }

    ensure_recovery_schema_ready_on(conn)?;

    #[allow(clippy::type_complexity)]
    let this_row: Option<(
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT rowid, created_at, post_commit_db_fingerprint, post_commit_files_fingerprint,
                    rollback_rel_dir, rollback_manifest_sha
             FROM sync_recovery_runs
             WHERE run_id = ?1",
            params![run_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((this_rowid, this_created_at, db_post_fp, db_files_fp, db_rb_rel, db_rb_sha)) =
        this_row
    else {
        return Err(RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "recovery run row is absent from live SQLite database; verified backup retained at {rb_rel:?}"
            ),
        });
    };
    if db_rb_rel.as_deref() != Some(rb_rel) {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "rollback_rel_dir mismatch against SQLite row: expected {:?}, got {:?}",
                db_rb_rel, rb_rel
            ),
        });
    }
    if db_rb_sha.is_none() || db_rb_sha != journal.rollback_manifest_sha {
        return Err(RecoveryError::RollbackVerificationFailed {
            run_id: run_id.to_string(),
            detail: format!(
                "rollback_manifest_sha mismatch against SQLite row: expected {:?}, got {:?}",
                db_rb_sha, journal.rollback_manifest_sha
            ),
        });
    }

    let newer_run: Option<String> = conn
        .query_row(
            "SELECT run_id FROM sync_recovery_runs
             WHERE run_id != ?1 AND (rowid > ?2 OR created_at > ?3)
             LIMIT 1",
            params![run_id, this_rowid, this_created_at],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(newer_id) = newer_run {
        return Err(RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "a newer recovery run ({newer_id}) has committed since this run; verified backup retained at {rb_rel:?}; inspect live library or take a new backup instead"
            ),
        });
    }

    let expected_db_fp = db_post_fp
        .or_else(|| journal.post_commit_db_fingerprint.clone())
        .ok_or_else(|| RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "missing post_commit_db_fingerprint; verified backup retained at {rb_rel:?}"
            ),
        })?;
    let live_db_fp = compute_rollback_guard_db_fingerprint_on(conn, Some(run_id))?.as_prefixed_str();
    if live_db_fp != expected_db_fp {
        return Err(RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "live SQLite database changed after recovery commit (expected {expected_db_fp}, live {live_db_fp}); verified backup retained at {rb_rel:?}; preserve newer edits or take a fresh backup before any manual restore"
            ),
        });
    }

    let expected_files_fp = db_files_fp
        .or_else(|| journal.post_commit_files_fingerprint.clone())
        .ok_or_else(|| RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "missing post_commit_files_fingerprint; verified backup retained at {rb_rel:?}"
            ),
        })?;
    let live_files_fp = compute_rollback_guard_files_fingerprint(data_dir, manifest, journal)?;
    if live_files_fp != expected_files_fp {
        return Err(RecoveryError::RollbackRejectedStale {
            run_id: run_id.to_string(),
            reason: format!(
                "live library files changed after recovery commit (expected {expected_files_fp}, live {live_files_fp}); verified backup retained at {rb_rel:?}; preserve newer file bytes before any manual restore"
            ),
        });
    }

    Ok(())
}

fn capture_rollback_guard_db_fingerprint(db: &Db, run_id: &str) -> RecoveryResult<String> {
    let conn = db.reader();
    ensure_recovery_schema_ready_on(&conn)?;
    Ok(compute_rollback_guard_db_fingerprint_on(&conn, Some(run_id))?.as_prefixed_str())
}

/// Durably revoke or pause a recovery run's matching `sync_destinations`
/// binding AND mark `sync_recovery_runs.phase = 'cancelled'` atomically inside
/// `BEGIN IMMEDIATE`, completely independent of rollback manifest availability
/// or file hashing.
///
/// Only as an optional secondary step (which can NEVER block or fail durable
/// revocation), if `guard_context` is provided and BOTH live SQLite and live
/// files match the pre-revocation guard fingerprints, updates
/// `post_commit_db_fingerprint` to reflect ONLY this binding revocation so safe
/// rollback stays available!
enum CancelGuardContext<'a> {
    ExactDb {
        expected_db_fp: &'a str,
        expected_files_fp: &'a str,
        manifest: &'a RollbackManifest,
        journal: &'a RecoveryJournal,
    },
    PublicationOwned {
        pre_pub_non_sync_fp: &'a Sha256Digest,
        expected_files_fp: &'a str,
        manifest: &'a RollbackManifest,
        journal: &'a RecoveryJournal,
    },
}

#[allow(clippy::too_many_arguments)]
fn revoke_binding_and_cancel_run_in_tx(
    db: &Db,
    run_id: &str,
    dest: &DestinationKey,
    approved_epoch: u64,
    new_dest_status: &str,
    reason: &str,
    guard_context: Option<CancelGuardContext<'_>>,
    now: i64,
) -> RecoveryResult<Option<String>> {
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_recovery_schema_ready_on(&tx)?;

    let was_unchanged = match guard_context {
        Some(CancelGuardContext::ExactDb {
            expected_db_fp,
            expected_files_fp,
            manifest,
            journal,
        }) => {
            let db_ok = compute_rollback_guard_db_fingerprint_on(&tx, Some(run_id))
                .map(|fp| fp.as_prefixed_str() == expected_db_fp)
                .unwrap_or(false);
            db_ok
                && compute_rollback_guard_files_fingerprint(&db.data_dir, manifest, journal)
                    .map(|ffp| ffp == expected_files_fp)
                    .unwrap_or(false)
        }
        Some(CancelGuardContext::PublicationOwned {
            pre_pub_non_sync_fp,
            expected_files_fp,
            manifest,
            journal,
        }) => {
            let non_sync_ok = compute_non_sync_db_fingerprint_on(&tx)
                .map(|fp| fp == *pre_pub_non_sync_fp)
                .unwrap_or(false);
            non_sync_ok
                && compute_rollback_guard_files_fingerprint(&db.data_dir, manifest, journal)
                    .map(|ffp| ffp == expected_files_fp)
                    .unwrap_or(false)
        }
        None => false,
    };

    let dest_rows_updated = tx.execute(
        "UPDATE sync_destinations
         SET status = ?1, is_active = 0, pause_reason = ?2, updated_at = ?3
         WHERE provider = ?4 AND account_id = ?5 AND library_id = ?6
           AND binding_epoch = ?7 AND is_active = 1 AND status = 'active'",
        params![
            new_dest_status,
            reason,
            now,
            dest.provider,
            dest.account_id,
            dest.library_id.as_str(),
            approved_epoch as i64,
        ],
    )?;
    tx.execute(
        "UPDATE sync_recovery_runs
         SET phase = ?1, last_error = ?2, updated_at = ?3
         WHERE run_id = ?4",
        params![RecoveryRunPhase::Cancelled.as_str(), reason, now, run_id],
    )?;

    // Optional secondary guard refresh: strictly non-fatal so it can NEVER roll
    // back the durable SQLite binding revocation above, and ONLY permitted when
    // this revocation actually transitioned the approved active binding so a
    // newer external pause/epoch bump is never absorbed into the rollback guard!
    let mut updated_fp = None;
    if was_unchanged && dest_rows_updated == 1 {
        if let Ok(new_fp) = compute_rollback_guard_db_fingerprint_on(&tx, Some(run_id)) {
            let fp_str = new_fp.as_prefixed_str();
            if tx
                .execute(
                    "UPDATE sync_recovery_runs SET post_commit_db_fingerprint = ?1 WHERE run_id = ?2",
                    params![fp_str, run_id],
                )
                .is_ok()
            {
                updated_fp = Some(fp_str);
            }
        }
    }

    tx.commit()?;
    Ok(updated_fp)
}

/// Finalize a v2 recovery phase inside `BEGIN IMMEDIATE` and advance
/// `post_commit_db_fingerprint` ONLY when:
/// 1. DB & files were unchanged prior to publish/resume,
/// 2. ZERO non-`sync_%` tables changed during publish/resume or hooks,
/// 3. ZERO tables (even `sync_%`) changed during `AfterPublishBeforeFinalize`,
/// 4. ZERO backed-up / owned library files changed during publish/resume or hooks.
///
/// Otherwise preserves the previous rollback guard fingerprint untouched so
/// stale rollback remains refused!
#[allow(clippy::too_many_arguments)]
fn finalize_v2_phase_and_preserve_guard_in_tx(
    db: &Db,
    run_id: &str,
    final_phase: RecoveryRunPhase,
    unchanged_before_publish: bool,
    pre_pub_non_sync_fp: &Sha256Digest,
    after_pub_full_db_fp: &str,
    expected_files_fp: &str,
    manifest: &RollbackManifest,
    journal: &RecoveryJournal,
    now: i64,
) -> RecoveryResult<Option<String>> {
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_recovery_schema_ready_on(&tx)?;

    tx.execute(
        "UPDATE sync_recovery_runs
         SET phase = ?1, last_error = NULL, updated_at = ?2
         WHERE run_id = ?3",
        params![final_phase.as_str(), now, run_id],
    )?;

    let updated_fp = if unchanged_before_publish {
        let live_non_sync = compute_non_sync_db_fingerprint_on(&tx)?;
        let live_full =
            compute_rollback_guard_db_fingerprint_on(&tx, Some(run_id))?.as_prefixed_str();
        let live_files =
            compute_rollback_guard_files_fingerprint(&db.data_dir, manifest, journal)?;
        if live_non_sync == *pre_pub_non_sync_fp
            && live_full == after_pub_full_db_fp
            && live_files == expected_files_fp
        {
            tx.execute(
                "UPDATE sync_recovery_runs SET post_commit_db_fingerprint = ?1 WHERE run_id = ?2",
                params![live_full, run_id],
            )?;
            Some(live_full)
        } else {
            None
        }
    } else {
        None
    };

    tx.commit()?;
    Ok(updated_fp)
}

fn verify_baseline_confirmed<P: SyncObjectProvider>(
    provider: &P,
    key: &ObjectKey,
    expected_bytes: &[u8],
) -> RecoveryResult<bool> {
    let expected = crate::sync::publish::ObjectMeta::from_bytes(expected_bytes);
    match provider.confirmation_status(key)? {
        ConfirmationStatus::Confirmed { meta } => {
            if meta != expected {
                return Err(RecoveryError::CorruptState(format!(
                    "confirmed migration baseline {key} metadata mismatch: expected {} ({} bytes), got {} ({} bytes)",
                    expected.digest, expected.byte_length, meta.digest, meta.byte_length
                )));
            }
            Ok(true)
        }
        ConfirmationStatus::Staged { meta, .. } => {
            if meta != expected {
                return Err(RecoveryError::CorruptState(format!(
                    "staged migration baseline {key} metadata mismatch"
                )));
            }
            Ok(false)
        }
        ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. } => Ok(false),
    }
}

#[allow(dead_code)]
pub(super) fn bind_destination_in_tx(
    tx: &rusqlite::Transaction<'_>,
    destination: &DestinationKey,
    protection_mode: ProtectionMode,
    last_synced_state_digest: Option<&str>,
    now: i64,
) -> RecoveryResult<BindingToken> {
    bind_destination_in_tx_with_switch(
        tx,
        destination,
        protection_mode,
        last_synced_state_digest,
        now,
        None,
    )
}

pub(super) fn bind_destination_in_tx_with_switch(
    tx: &rusqlite::Transaction<'_>,
    destination: &DestinationKey,
    protection_mode: ProtectionMode,
    last_synced_state_digest: Option<&str>,
    now: i64,
    allow_account_switch_from: Option<&DestinationKey>,
) -> RecoveryResult<BindingToken> {
    // Reject if another destination is currently active or has an unresolved stage.
    let other_active: Option<(String, String, String)> = tx
        .query_row(
            "SELECT provider, account_id, library_id
             FROM sync_destinations
             WHERE is_active = 1
               AND NOT (provider = ?1 AND account_id = ?2 AND library_id = ?3)
             LIMIT 1",
            params![
                destination.provider,
                destination.account_id,
                destination.library_id.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((p, a, l)) = other_active {
        return Err(RecoveryError::DurablePublish(
            crate::sync::publish::DurablePublishError::AnotherDestinationActive {
                provider: p,
                account_id: a,
                library_id: l,
            },
        ));
    }

    let other_staged: Option<(String, String, String)> = tx
        .query_row(
            "SELECT provider, account_id, library_id
             FROM sync_staged_generations
             WHERE NOT (provider = ?1 AND account_id = ?2 AND library_id = ?3)
             LIMIT 1",
            params![
                destination.provider,
                destination.account_id,
                destination.library_id.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((p, a, l)) = other_staged {
        return Err(RecoveryError::DurablePublish(
            crate::sync::publish::DurablePublishError::OtherDestinationHasUnresolvedStage {
                provider: p,
                account_id: a,
                library_id: l,
            },
        ));
    }

    // Refuse fresh binding for the same provider when ANY prior row is paused
    // (`paused_account_mismatch` or `paused_unsupported`), even with zero
    // staged objects, unless it is the explicitly user-confirmed account-switch
    // source (which has already been checked for zero unresolved stages above).
    let mut paused_stmt = tx.prepare(
        "SELECT account_id, library_id, status, pause_reason
         FROM sync_destinations
         WHERE provider = ?1
           AND status IN ('paused_account_mismatch', 'paused_unsupported')
           AND NOT (provider = ?1 AND account_id = ?2 AND library_id = ?3)
         ORDER BY account_id ASC, library_id ASC",
    )?;
    let paused_rows: Vec<(String, String, String, Option<String>)> = paused_stmt
        .query_map(
            params![
                destination.provider,
                destination.account_id,
                destination.library_id.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    drop(paused_stmt);

    let mut switch_source_to_disconnect: Option<DestinationKey> = None;
    for (paused_acct, paused_lib, status, pause_reason) in paused_rows {
        let matches_allowed = status == "paused_account_mismatch"
            && allow_account_switch_from.is_some_and(|prev| {
                prev.provider == destination.provider
                    && prev.account_id == paused_acct
                    && prev.library_id.as_str() == paused_lib
            });
        if matches_allowed {
            if let Some(prev) = allow_account_switch_from {
                switch_source_to_disconnect = Some(prev.clone());
            }
            continue;
        }
        let parsed_status = crate::sync::publish::DestinationStatus::parse(&status)?;
        return Err(RecoveryError::DurablePublish(
            DurablePublishError::DestinationPaused {
                status: parsed_status,
                reason: pause_reason.unwrap_or(status),
            },
        ));
    }

    let existing: Option<(i64, String, i64, String, Option<String>)> = tx
        .query_row(
            "SELECT binding_epoch, status, is_active, protection_mode, pause_reason
             FROM sync_destinations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                destination.provider,
                destination.account_id,
                destination.library_id.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;

    let binding_epoch = match existing {
        Some((epoch_i64, status, is_active, stored_mode, pause_reason)) => {
            if stored_mode != protection_mode.as_str() {
                return Err(RecoveryError::DurablePublish(
                    crate::sync::publish::DurablePublishError::ProtectionModeMismatch {
                        stored: stored_mode,
                        requested: protection_mode.as_str().to_string(),
                    },
                ));
            }
            let epoch = u64::try_from(epoch_i64)
                .map_err(|_| RecoveryError::CorruptState("negative binding_epoch".into()))?;
            if status == "active" && is_active == 1 {
                if let Some(digest) = last_synced_state_digest {
                    tx.execute(
                        "UPDATE sync_destinations
                         SET last_synced_state_digest = ?1, updated_at = ?2
                         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
                        params![
                            digest,
                            now,
                            destination.provider,
                            destination.account_id,
                            destination.library_id.as_str(),
                        ],
                    )?;
                }
                epoch
            } else if status == "disconnected" {
                let next_epoch = epoch.checked_add(1).ok_or_else(|| {
                    RecoveryError::CorruptState("binding_epoch overflow".into())
                })?;
                tx.execute(
                    "UPDATE sync_destinations
                     SET binding_epoch = ?1, status = 'active', is_active = 1,
                         pause_reason = NULL,
                         last_synced_state_digest = COALESCE(?2, last_synced_state_digest),
                         updated_at = ?3
                     WHERE provider = ?4 AND account_id = ?5 AND library_id = ?6",
                    params![
                        next_epoch as i64,
                        last_synced_state_digest,
                        now,
                        destination.provider,
                        destination.account_id,
                        destination.library_id.as_str(),
                    ],
                )?;
                next_epoch
            } else {
                let parsed_status = crate::sync::publish::DestinationStatus::parse(&status)?;
                return Err(RecoveryError::DurablePublish(
                    crate::sync::publish::DurablePublishError::DestinationPaused {
                        status: parsed_status,
                        reason: pause_reason.unwrap_or(status),
                    },
                ));
            }
        }
        None => {
            tx.execute(
                "INSERT INTO sync_destinations
                   (provider, account_id, library_id, binding_epoch, status, is_active,
                    protection_mode, pause_reason, last_synced_state_digest, updated_at)
                 VALUES (?1, ?2, ?3, 1, 'active', 1, ?4, NULL, ?5, ?6)",
                params![
                    destination.provider,
                    destination.account_id,
                    destination.library_id.as_str(),
                    protection_mode.as_str(),
                    last_synced_state_digest,
                    now,
                ],
            )?;
            1
        }
    };

    if let Some(prev) = switch_source_to_disconnect {
        tx.execute(
            "UPDATE sync_destinations
             SET status = 'disconnected', pause_reason = NULL, updated_at = ?1
             WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
               AND status = 'paused_account_mismatch' AND is_active = 0",
            params![
                now,
                prev.provider,
                prev.account_id,
                prev.library_id.as_str(),
            ],
        )?;
    }

    Ok(BindingToken {
        destination: destination.clone(),
        binding_epoch,
    })
}

fn delete_visible_book_cascade_in_tx(
    tx: &rusqlite::Transaction<'_>,
    book_id: &str,
) -> RecoveryResult<()> {
    tx.execute("DELETE FROM bookmarks WHERE book_id = ?1", params![book_id])?;
    tx.execute(
        "DELETE FROM highlights WHERE book_id = ?1",
        params![book_id],
    )?;
    tx.execute(
        "DELETE FROM vocab_words WHERE book_id = ?1",
        params![book_id],
    )?;
    tx.execute(
        "DELETE FROM collection_books WHERE book_id = ?1",
        params![book_id],
    )?;
    tx.execute(
        "DELETE FROM book_settings WHERE book_id = ?1",
        params![book_id],
    )?;
    let chat_ids: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM chats WHERE book_id = ?1")?;
        let out = stmt
            .query_map(params![book_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        out
    };
    for cid in &chat_ids {
        tx.execute("DELETE FROM chat_messages WHERE chat_id = ?1", params![cid])?;
    }
    tx.execute("DELETE FROM chats WHERE book_id = ?1", params![book_id])?;
    tx.execute("DELETE FROM books WHERE id = ?1", params![book_id])?;
    Ok(())
}

fn prune_baseline_tombstoned_children_in_tx(
    tx: &rusqlite::Transaction<'_>,
    baseline: &super::baseline::MigrationBaseline,
    merged_proj: &ReplicaProjection,
    decisions: &BTreeMap<String, ConflictDecisionChoice>,
) -> RecoveryResult<()> {
    for (entity, ids) in &baseline.tombstones {
        for id in ids.keys() {
            match entity.as_str() {
                "highlight" => {
                    if merged_proj.highlights.contains_key(id) {
                        continue;
                    }
                    if decisions.get(&format!("highlight:{id}:deleted_vs_local_edit"))
                        != Some(&ConflictDecisionChoice::KeepLocalAsNewEdit)
                    {
                        tx.execute("DELETE FROM highlights WHERE id = ?1", params![id])?;
                    }
                }
                "bookmark" => {
                    if merged_proj.bookmarks.contains_key(id) {
                        continue;
                    }
                    tx.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
                }
                "vocab" => {
                    if merged_proj.vocab_words.contains_key(id) {
                        continue;
                    }
                    tx.execute("DELETE FROM vocab_words WHERE id = ?1", params![id])?;
                }
                "collection" => {
                    if merged_proj.collections.contains_key(id) {
                        continue;
                    }
                    tx.execute(
                        "DELETE FROM collection_books WHERE collection_id = ?1",
                        params![id],
                    )?;
                    tx.execute("DELETE FROM collections WHERE id = ?1", params![id])?;
                }
                "collection_book" => {
                    if let Some((col, book)) = id.split_once(':') {
                        if merged_proj
                            .collection_memberships
                            .iter()
                            .any(|m| m.collection_id == col && m.book_id == book)
                        {
                            continue;
                        }
                        tx.execute(
                            "DELETE FROM collection_books WHERE collection_id = ?1 AND book_id = ?2",
                            params![col, book],
                        )?;
                    }
                }
                "chat" => {
                    if merged_proj.chats.contains_key(id) {
                        continue;
                    }
                    let msg_ids: Vec<String> = {
                        let mut stmt =
                            tx.prepare("SELECT id FROM chat_messages WHERE chat_id = ?1")?;
                        let out = stmt
                            .query_map(params![id], |r| r.get(0))?
                            .collect::<Result<Vec<_>, _>>()?;
                        out
                    };
                    let mut kept_any_msg = false;
                    for msg_id in msg_ids {
                        if merged_proj.chat_messages.contains_key(&msg_id) {
                            kept_any_msg = true;
                        } else {
                            tx.execute("DELETE FROM chat_messages WHERE id = ?1", params![msg_id])?;
                        }
                    }
                    if !kept_any_msg {
                        tx.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
                    }
                }
                "chat_message" => {
                    if merged_proj.chat_messages.contains_key(id) {
                        continue;
                    }
                    tx.execute("DELETE FROM chat_messages WHERE id = ?1", params![id])?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

struct ExternalCancelGuard<'a, P: SyncObjectProvider> {
    provider: &'a mut P,
}

impl<'a, P: SyncObjectProvider> ExternalCancelGuard<'a, P> {
    fn attach(provider: &'a mut P, flag: Arc<AtomicBool>) -> Self {
        provider.set_external_cancellation_flag(Some(flag));
        Self { provider }
    }

    fn attach_optional(provider: &'a mut P, flag: Option<Arc<AtomicBool>>) -> Self {
        provider.set_external_cancellation_flag(flag);
        Self { provider }
    }
}

impl<P: SyncObjectProvider> Drop for ExternalCancelGuard<'_, P> {
    fn drop(&mut self) {
        self.provider.set_external_cancellation_flag(None);
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_remote_safe_before_publish<P: SyncObjectProvider>(
    db: &Db,
    destination: &DestinationKey,
    provider: &P,
    expected_mode: ProtectionMode,
    runtime_mode: PublicationRuntimeMode,
    scenario: RecoveryScenario,
    will_publish_new_baseline: bool,
    expected_remote_writers_at_preview: Option<bool>,
    already_attempted_publish: bool,
    expected_baseline_id: Option<&Sha256Digest>,
    expected_baseline_key: Option<&ObjectKey>,
    expected_baseline_bytes: Option<&[u8]>,
    allow_multiple_if_explicitly_selected: bool,
) -> RecoveryResult<()> {
    let library_id = &destination.library_id;
    provider.validate_runtime_and_protection_mode(expected_mode, runtime_mode)?;

    let (remote_state, scans) =
        match reconstruct_library_view_with_mode(provider, library_id, Some(expected_mode)) {
            Ok(res) => res,
            Err(ReconstructError::Format(err)) => {
                return Err(RecoveryError::CorruptState(format!(
                    "incompatible remote writer format/protection_mode detected before publication ({err}); publication refused and rollback backup retained"
                )));
            }
            Err(err) => return Err(RecoveryError::Reconstruct(err)),
        };

    let local_staged = if already_attempted_publish {
        load_staged_generation_summary(db, destination)?
    } else {
        None
    };

    let mut remote_writer_ids = BTreeSet::new();
    for (wid, scan) in &scans {
        if scan.selected.is_none() || !scan.skipped_incomplete.is_empty() {
            // Allow repairing ONLY a proven exact local in-flight staged manifest
            // (e.g. manifest confirmed while one referenced chunk failed and awaits
            // retry by the durable uploader); keep incomplete peers blocked!
            let is_own_exact_in_flight_stage = already_attempted_publish
                && local_staged.as_ref().is_some_and(|staged| {
                    staged.writer_id == *wid
                        && !scan.skipped_incomplete.is_empty()
                        && scan
                            .skipped_incomplete
                            .iter()
                            .all(|(mk, _)| *mk == staged.manifest_key)
                        && is_exact_staged_manifest_in_flight(provider, staged).unwrap_or(false)
                });
            if !is_own_exact_in_flight_stage {
                return Err(RecoveryError::CorruptState(format!(
                    "remote writer {wid} has incomplete generation(s) before publication; retry after remote state settles (rollback backup retained)"
                )));
            }
        }
        if scan.selected.is_some() {
            remote_writer_ids.insert(*wid);
        }
    }

    if (scenario.is_empty_v2_start()
        || (scenario == RecoveryScenario::LegacyMigrateToV2
            && expected_remote_writers_at_preview == Some(false)))
        && !already_attempted_publish
        && !remote_writer_ids.is_empty()
    {
        return Err(RecoveryError::CorruptState(format!(
            "destination library {} is no longer empty before initial publication ({} writer(s) present); retry with fresh preview or roll back using retained backup",
            library_id.as_str(),
            remote_writer_ids.len()
        )));
    }

    let discovery = discover_and_verify_remote_baselines(
        provider,
        library_id,
        runtime_mode,
        &remote_state,
        &remote_writer_ids,
    )?;

    let lib_prefix = ObjectKey::library_prefix(library_id);
    let writers_prefix = format!("v2/libraries/{}/writers/", library_id.as_str());
    let migrations_prefix = ObjectKey::migrations_prefix(library_id);

    // A committed or resuming JoinExistingV2 — OR a LegacyMigrateToV2 whose
    // journal does NOT explicitly prove a fresh new-baseline setup with zero
    // prior remote writers (including `Some(true)` and pre-upgrade `None`) —
    // must fail closed with `remote_library_missing` if the destination is
    // absent before publication, keeping local work + rollback backup intact!
    if (scenario == RecoveryScenario::JoinExistingV2
        || (scenario == RecoveryScenario::LegacyMigrateToV2
            && !(will_publish_new_baseline
                && expected_remote_writers_at_preview == Some(false))))
        && remote_writer_ids.is_empty()
        && matches!(discovery, RemoteBaselineDiscovery::None)
    {
        return Err(RecoveryError::CorruptState(format!(
            "remote_library_missing: destination library {} is no longer present before publication; retry after restoring access or roll back using retained backup",
            library_id.as_str()
        )));
    }

    // Never publish a fresh library or fresh legacy migration baseline into a
    // destination that already holds unverified/partial remote files or
    // placeholders without a verified writer or baseline.
    if (scenario.is_empty_v2_start()
        || (scenario == RecoveryScenario::LegacyMigrateToV2
            && will_publish_new_baseline
            && expected_remote_writers_at_preview == Some(false)))
        && !already_attempted_publish
        && remote_writer_ids.is_empty()
        && matches!(discovery, RemoteBaselineDiscovery::None)
    {
        let existing_entries = provider.list_prefix(&lib_prefix)?;
        if !existing_entries.is_empty()
            || provider.has_unresolved_placeholders(&lib_prefix)
            || provider.has_unconfirmed_objects(&lib_prefix)
        {
            return Err(RecoveryError::CorruptState(format!(
                "incomplete_remote_state: unverified or partial remote files exist under {lib_prefix} without a verified writer or migration baseline; publication refused and rollback backup retained"
            )));
        }
    }
    if let Some(reason) = provider.unresolved_discovery_reason(&lib_prefix) {
        return Err(RecoveryError::CorruptState(format!(
            "incomplete or unresolved remote discovery under {lib_prefix} ({reason}); publication refused and rollback backup retained"
        )));
    }
    if provider.has_unresolved_placeholders(&writers_prefix) {
        return Err(RecoveryError::CorruptState(format!(
            "unresolved remote writer placeholder(s) remain under {writers_prefix}; publication refused and rollback backup retained"
        )));
    }

    match discovery {
        RemoteBaselineDiscovery::Unverifiable { object_key, reason } => {
            return Err(RecoveryError::CorruptState(format!(
                "unverifiable or incompatible remote migration baseline at {object_key} ({reason}); publication refused and rollback backup retained"
            )));
        }
        RemoteBaselineDiscovery::IncompatibleWithRemote { candidate, reason } => {
            return Err(RecoveryError::CorruptState(format!(
                "remote migration baseline {} is incompatible with remote state ({reason}); publication refused and rollback backup retained",
                candidate.baseline_id
            )));
        }
        RemoteBaselineDiscovery::MissingOrDelayed {
            suspected_baseline_writers,
        } => {
            // Allow resuming OUR OWN half-confirmed first migration where our
            // writer manifest confirmed before our identical baseline finished
            // uploading, provided no remote baseline placeholder is unresolved.
            let own_partial_migration = will_publish_new_baseline
                && already_attempted_publish
                && !provider.has_unresolved_placeholders(&migrations_prefix)
                && expected_baseline_key
                    .zip(expected_baseline_bytes)
                    .and_then(|(k, b)| {
                        decode_migration_baseline(library_id, runtime_mode, k, b)
                            .ok()
                            .and_then(|bl| bl.parsed_baseline_writer_id().ok())
                    })
                    .is_some_and(|own_bw| {
                        !suspected_baseline_writers.is_empty()
                            && suspected_baseline_writers.iter().all(|w| *w == own_bw)
                    });
            if !own_partial_migration {
                return Err(RecoveryError::CorruptState(
                    "remote migration baseline is missing, delayed, or an unresolved placeholder; publication refused and rollback backup retained"
                        .to_string(),
                ));
            }
        }
        RemoteBaselineDiscovery::None => {
            if !will_publish_new_baseline && expected_baseline_id.is_some() {
                return Err(RecoveryError::CorruptState(
                    "expected remote migration baseline disappeared before publication; publication refused and rollback backup retained"
                        .to_string(),
                ));
            }
        }
        RemoteBaselineDiscovery::SingleVerified { candidate } => {
            let cand_mode = candidate.baseline.parsed_protection_mode()?;
            if cand_mode != expected_mode {
                return Err(RecoveryError::CorruptState(format!(
                    "remote migration baseline {} protection_mode mismatch (expected {}, got {}); publication refused and rollback backup retained",
                    candidate.baseline_id,
                    expected_mode.as_str(),
                    cand_mode.as_str()
                )));
            }
            match expected_baseline_id {
                Some(exp_id) if candidate.baseline_id == *exp_id => {
                    if let Some(exp_key) = expected_baseline_key {
                        if candidate.object_key != *exp_key {
                            return Err(RecoveryError::CorruptState(format!(
                                "remote migration baseline key mismatch (expected {exp_key}, got {}); publication refused and rollback backup retained",
                                candidate.object_key
                            )));
                        }
                    }
                    if let Some(exp_bytes) = expected_baseline_bytes {
                        if candidate.raw_bytes.as_slice() != exp_bytes {
                            return Err(RecoveryError::CorruptState(
                                "remote migration baseline bytes differ from approved baseline; publication refused and rollback backup retained"
                                    .to_string(),
                            ));
                        }
                    }
                }
                Some(exp_id) => {
                    return Err(RecoveryError::CorruptState(format!(
                        "competing remote migration baseline {} appeared (expected {}); publication refused and rollback backup retained",
                        candidate.baseline_id, exp_id
                    )));
                }
                None => {
                    return Err(RecoveryError::CorruptState(format!(
                        "unexpected remote migration baseline {} appeared before publication; publication refused and rollback backup retained",
                        candidate.baseline_id
                    )));
                }
            }
        }
        RemoteBaselineDiscovery::MultipleIncompatible { candidates } => {
            let allowed = !will_publish_new_baseline
                && allow_multiple_if_explicitly_selected
                && expected_baseline_id.is_some_and(|exp_id| {
                    candidates.iter().any(|c| {
                        c.baseline_id == *exp_id
                            && c.compatible_with_remote_state
                            && c.baseline
                                .parsed_protection_mode()
                                .is_ok_and(|m| m == expected_mode)
                    })
                });
            if !allowed {
                return Err(RecoveryError::CorruptState(format!(
                    "multiple competing remote migration baselines ({}) detected before publication; publication refused and rollback backup retained",
                    candidates.len()
                )));
            }
        }
    }

    // If this run is publishing a baseline and the key is already locally staged
    // or confirmed on the provider, verify its metadata matches our exact bytes.
    if will_publish_new_baseline {
        if let (Some(exp_key), Some(exp_bytes)) = (expected_baseline_key, expected_baseline_bytes) {
            let expected_meta = ObjectMeta::from_bytes(exp_bytes);
            match provider.confirmation_status(exp_key)? {
                ConfirmationStatus::Confirmed { meta }
                | ConfirmationStatus::Staged { meta, .. } => {
                    if meta != expected_meta {
                        return Err(RecoveryError::CorruptState(format!(
                            "existing staged/confirmed migration baseline {exp_key} metadata mismatch; publication refused and rollback backup retained"
                        )));
                    }
                }
                ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. } => {}
            }
        }
    }

    Ok(())
}

fn publish_baseline_if_needed<P: SyncObjectProvider>(
    encoded_baseline: &Option<EncodedMigrationBaseline>,
    will_publish_new_baseline: bool,
    provider: &mut P,
) -> RecoveryResult<(Option<PutOutcome>, bool)> {
    if !will_publish_new_baseline {
        return Ok((None, true));
    }
    let Some(enc) = encoded_baseline else {
        return Ok((None, true));
    };
    let expected = crate::sync::publish::ObjectMeta::from_bytes(&enc.bytes);
    let put = provider.put_immutable(&enc.object_key, &enc.bytes)?;
    let confirmed = match &put {
        PutOutcome::AlreadyConfirmed { meta } => {
            if meta != &expected {
                return Err(RecoveryError::CorruptState(format!(
                    "already-confirmed migration baseline {} metadata mismatch",
                    enc.object_key
                )));
            }
            true
        }
        _ => verify_baseline_confirmed(provider, &enc.object_key, &enc.bytes)?,
    };
    Ok((Some(put), confirmed))
}

fn update_run_phase_in_db(
    db: &Db,
    run_id: &str,
    phase: RecoveryRunPhase,
    last_error: Option<&str>,
    now: i64,
) -> RecoveryResult<()> {
    db.with_tx(|tx| {
        tx.execute(
            "UPDATE sync_recovery_runs SET phase = ?1, last_error = ?2, updated_at = ?3
             WHERE run_id = ?4",
            params![phase.as_str(), last_error, now, run_id],
        )?;
        Ok(())
    })?;
    Ok(())
}

fn write_journal_atomic(run_abs_dir: &Path, journal: &RecoveryJournal) -> RecoveryResult<()> {
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|e| RecoveryError::CorruptState(format!("encode recovery journal: {e}")))?;
    write_bytes_atomic(&run_abs_dir.join("journal.json"), &bytes)
}

fn read_journal(run_abs_dir: &Path) -> RecoveryResult<RecoveryJournal> {
    let path = run_abs_dir.join("journal.json");
    let bytes = fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            RecoveryError::RunNotFound {
                run_id: run_abs_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string(),
            }
        } else {
            RecoveryError::Io(e)
        }
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|e| RecoveryError::CorruptState(format!("decode recovery journal: {e}")))
}

fn write_bytes_atomic(dest: &Path, bytes: &[u8]) -> RecoveryResult<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension(format!("tmp-{}", Uuid::new_v4()));
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn stream_hash_file(path: &Path) -> RecoveryResult<(u64, Sha256Digest)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok((total, Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?))
}

fn stream_copy_and_hash(src: &Path, dst: &Path) -> RecoveryResult<(u64, Sha256Digest)> {
    let mut input = File::open(src)?;
    let mut output = File::create(dst)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    output.sync_all()?;
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok((total, Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?))
}

fn copy_and_verify_file(
    src: &Path,
    dst: &Path,
    expected_digest: &str,
    expected_len: u64,
) -> RecoveryResult<()> {
    let (len, digest) = stream_copy_and_hash(src, dst)?;
    if len != expected_len || digest.as_prefixed_str() != expected_digest {
        let _ = fs::remove_file(dst);
        return Err(RecoveryError::CorruptState(format!(
            "copied file digest/size mismatch: expected {expected_digest} ({expected_len} bytes), got {digest} ({len} bytes)"
        )));
    }
    Ok(())
}
