//! Safe library recovery, legacy migration preview, reproducible shared
//! migration baseline, verified rollback, and durable restart (#370 M5a).
//!
//! Operates strictly over disposable/local SQLite libraries, injected read-only
//! `LegacySource` instances, and the offline `SyncObjectProvider` boundary
//! (`PublicationRuntimeMode::OfflineSimulator` for draft wire objects).
//! Keeps production sync dormant and leaves UI, Electron IPC, startup hooks,
//! and real cloud adapters to M4b/M5b/M5c.

pub mod baseline;
pub mod executor;
pub mod inventory;
pub mod legacy_source;
pub mod planner;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::error::AppError;
use crate::sync::format::FormatError;
use crate::sync::merge::MergeError;
use crate::sync::publish::{
    ensure_publication_schema_ready_on, DurablePublishError, ProviderError, PublishError,
    ReconstructError,
};
use crate::sync::reconcile::{ensure_reconcile_schema_ready_on, ReconcileError};

pub use baseline::{
    build_migration_baseline, decode_migration_baseline, detect_subsequent_legacy_writes,
    discover_and_verify_remote_baselines, encode_migration_baseline, load_migration_baselines,
    BaselineBookProvenance, BaselineBookmarkProvenance, BaselineChatMessageProvenance,
    BaselineChatProvenance, BaselineCollectionProvenance, BaselineContentRef,
    BaselineHighlightProvenance, BaselineMembershipProvenance, BaselineOriginKind,
    BaselineReadingPosition, BaselineVocabProvenance, BaselineWriterCoverageWire,
    EncodedMigrationBaseline, MigrationBaseline, RemoteBaselineDiscovery,
    StoredMigrationBaselineRecord, SubsequentLegacyWrite, VerifiedRemoteBaselineCandidate,
    MIGRATION_BASELINE_VERSION,
};
pub use executor::{
    cancel_recovery_run, commit_recovery, commit_recovery_with_account_switch, load_recovery_runs,
    mark_pending_publication_cancelled_on_disconnect, precheck_rollback_eligibility,
    resume_recovery, resume_recovery_cancellable, rollback_recovery_run,
    rollback_recovery_run_with_hook,
    validate_canonical_run_id, AccountIdentityObserver, AvailableSpaceProvider, CancellationToken,
    CommitRecoveryReport, CopyFailureHook, DefaultSpaceProvider, FixedSpaceProvider,
    RecoveryBoundary, RecoveryBoundaryHook, RecoveryConfirmation, RecoveryJournal,
    RecoveryRunRecord, ResumeRecoveryReport, RollbackBoundary, RollbackBoundaryHook,
    RollbackManifest, RollbackReport, SharedAccountObserver, StaticAccountObserver,
};
pub use inventory::{
    inventory_legacy_source, inventory_local_library, LegacySourceInventory, LegacyWriterCoverage,
    LocalInventory, LocalPendingEvent, LocalReplayCursor, MaterializedBook, MaterializedBookmark,
    MaterializedChat, MaterializedChatMessage, MaterializedCollection, MaterializedHighlight,
    MaterializedLibrary, MaterializedMembership, MaterializedVocab, McpNotifyMarker,
    VerifiedAssetState, PRE_SYNC_DEVICE_SENTINEL,
};
pub use legacy_source::{
    detect_local_evidence, hash_legacy_device_id, validate_legacy_rel_path, DirectoryLegacySource,
    LegacyAssetFileEntry, LegacyBookImportPayload, LegacyBookRow, LegacyBookmarkPayload,
    LegacyBookmarkRow, LegacyChatMessagePayload, LegacyChatMessageRow, LegacyChatRow,
    LegacyCollectionBookRow, LegacyCollectionRow, LegacyDeviceFileEntry, LegacyEvent,
    LegacyEventBody, LegacyHighlightPayload, LegacyHighlightRow, LegacySnapshot,
    LegacySnapshotState, LegacySource, LegacySourceListing, LegacyTombstoneRow,
    LegacyTranslationPayload, LegacyVocabPayload, LegacyVocabRow, LocalRecoveryEvidence,
    SimulatedLegacyEntry, SimulatedLegacySource, SourceCopyOutcome, SourceFileAvailability,
    SourceReadOutcome, LEGACY_EVENT_SCHEMA_VERSION, LEGACY_SETTINGS_FILE,
    LEGACY_SNAPSHOT_SCHEMA_VERSION,
};
pub use planner::{
    preview_recovery, preview_recovery_with_account_switch, ConflictDecisionChoice, ConflictItem,
    ConflictKind, PreviewRequest, PreviewSummaryCounts, ProvenLocalEditSummary, RecoveryBlocker,
    RecoveryPreview, RecoveryScenario,
};

/// Minimum SQLite schema version required by M5a durable recovery tables.
pub const RECOVERY_SCHEMA_VERSION: i64 = 18;

pub(crate) const RECOVERY_RUNS_REL_DIR: &str = ".sync-recovery/runs";

const REQUIRED_M5A_TABLES: &[&str] = &["sync_recovery_runs", "sync_migration_baselines"];

/// Durable phase of one recovery/migration execution run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryRunPhase {
    Staging,
    RollbackVerified,
    ApplyingFiles,
    DbCommitted,
    Publishing,
    Completed,
    RollingBack,
    RolledBack,
    Cancelled,
    Failed,
}

impl RecoveryRunPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Staging => "staging",
            Self::RollbackVerified => "rollback_verified",
            Self::ApplyingFiles => "applying_files",
            Self::DbCommitted => "db_committed",
            Self::Publishing => "publishing",
            Self::Completed => "completed",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> RecoveryResult<Self> {
        match raw {
            "staging" => Ok(Self::Staging),
            "rollback_verified" => Ok(Self::RollbackVerified),
            "applying_files" => Ok(Self::ApplyingFiles),
            "db_committed" => Ok(Self::DbCommitted),
            "publishing" => Ok(Self::Publishing),
            "completed" => Ok(Self::Completed),
            "rolling_back" => Ok(Self::RollingBack),
            "rolled_back" => Ok(Self::RolledBack),
            "cancelled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            other => Err(RecoveryError::CorruptState(format!(
                "invalid sync_recovery_runs phase {other:?}"
            ))),
        }
    }
}

/// Explicitly unresolved input that must never be silently dropped or treated
/// as a deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "item_kind", rename_all = "snake_case")]
pub enum UnresolvedItem {
    IncompleteSourceListing {
        reason: String,
    },
    EvictedLegacyMetadata {
        kind: String,
        device_id_hash: String,
    },
    UnavailableLegacyMetadata {
        kind: String,
        device_id_hash: String,
        reason: String,
    },
    MalformedLegacyMetadata {
        kind: String,
        device_id_hash: String,
        detail: String,
    },
    MalformedLegacyLogLine {
        device_id_hash: String,
        line_number: usize,
        detail: String,
    },
    MalformedLegacyEvent {
        event_id: String,
        detail: String,
    },
    MalformedPendingEvent {
        outbox_id: String,
        detail: String,
    },
    EvictedBookOriginal {
        book_id: String,
    },
    MissingBookOriginal {
        book_id: String,
    },
    UnavailableBookOriginal {
        book_id: String,
        reason: String,
    },
    EvictedCoverOriginal {
        book_id: String,
    },
    UnavailableCoverOriginal {
        book_id: String,
        reason: String,
    },
    OrphanAnnotation {
        origin: String,
        entity_kind: String,
        entity_id: String,
        missing_parent_id: String,
    },
    BrokenCollectionLink {
        origin: String,
        collection_id: String,
        book_id: String,
    },
}

/// Recoverable diagnostic explaining incompatible IDs, formats, or payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "diagnostic_kind", rename_all = "snake_case")]
pub enum RecoveryDiagnostic {
    IncompatibleEntityId {
        origin: String,
        kind: String,
        raw_id: String,
    },
    UnsupportedBookFormat {
        book_id: String,
        format: String,
    },
    UnsupportedLegacyFormat {
        kind: String,
        version: u32,
    },
    InvalidAssetPayload {
        book_id: String,
        asset_kind: String,
        reason: String,
    },
    InvalidEntityField {
        origin: String,
        kind: String,
        entity_id: String,
        field: String,
        detail: String,
    },
    UnsupportedRemoteFormat {
        object_key: String,
        detail: String,
    },
}

#[derive(Debug, Error)]
pub enum RecoveryError {
    #[error("recovery database schema v{actual} requires v{expected}")]
    SchemaNotReady { actual: i64, expected: i64 },
    #[error("invalid legacy source path: {path:?}")]
    InvalidLegacyPath { path: String },
    #[error("recovery cancelled: {reason}")]
    Cancelled { reason: String },
    #[error("stale recovery preview; re-preview required: {reason}")]
    StalePreview { reason: String },
    #[error("account identity changed before or during recovery: expected {expected:?}, observed {observed:?}")]
    AccountChanged {
        expected: String,
        observed: Option<String>,
    },
    #[error("library identity mismatch: expected {expected:?}, got {actual:?}")]
    LibraryMismatch { expected: String, actual: String },
    #[error("insufficient disk space for safe staging and rollback: required {required_bytes} bytes, available {available_bytes} bytes")]
    InsufficientSpace {
        required_bytes: u64,
        available_bytes: u64,
    },
    #[error("recovery blocked by unresolved preview blockers: {reasons:?}")]
    Blocked { reasons: Vec<String> },
    #[error("missing explicit decision for conflict {conflict_id:?}")]
    MissingDecision { conflict_id: String },
    #[error("invalid or unexpected decision for conflict {conflict_id:?}: {detail}")]
    InvalidDecision { conflict_id: String, detail: String },
    #[error("invalid or symlinked active library path {path:?}: {reason}")]
    InvalidActivePath { path: String, reason: String },
    #[error("unresolved original asset(s): {detail}")]
    UnresolvedOriginals { detail: String },
    #[error("explicit publish approval is required to write to a sync destination")]
    PublishNotApproved,
    #[error("local-only copy-back must never bind or publish to a remote sync destination")]
    PublishForbiddenForLocalOnly,
    #[error("interrupted at recovery boundary {boundary:?}: {reason}")]
    InterruptedAtBoundary {
        boundary: RecoveryBoundary,
        run_id: String,
        reason: String,
    },
    #[error("rollback verification failed for run {run_id:?}: {detail}")]
    RollbackVerificationFailed { run_id: String, detail: String },
    #[error("rollback rejected for run {run_id:?}: {reason}")]
    RollbackRejectedStale { run_id: String, reason: String },
    #[error("rollback interrupted at boundary {boundary:?}: {reason}")]
    RollbackInterruptedAtBoundary {
        boundary: RollbackBoundary,
        run_id: String,
        reason: String,
    },
    #[error("cross-destination single-library history conflict: {reason}")]
    CrossDestinationHistoryConflict { reason: String },
    #[error("sync consent revoked or destination changed: {reason}")]
    ConsentRevoked { reason: String },
    #[error("missing required recovery input: {detail}")]
    MissingRequiredInput { detail: String },
    #[error("recovery run {run_id:?} not found")]
    RunNotFound { run_id: String },
    #[error("asset staging copy failed for {book_id:?}: {detail}")]
    StagingCopyFailed { book_id: String, detail: String },
    #[error("format error: {0}")]
    Format(#[from] FormatError),
    #[error("merge error: {0}")]
    Merge(#[from] MergeError),
    #[error("publish error: {0}")]
    Publish(#[from] PublishError),
    #[error("durable publish error: {0}")]
    DurablePublish(#[from] DurablePublishError),
    #[error("reconstruct error: {0}")]
    Reconstruct(#[from] ReconstructError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("reconcile error: {0}")]
    Reconcile(#[from] ReconcileError),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("application error: {0}")]
    App(#[from] AppError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt recovery state: {0}")]
    CorruptState(String),
}

pub type RecoveryResult<T> = Result<T, RecoveryError>;

pub(crate) fn ensure_recovery_schema_ready_on(conn: &Connection) -> RecoveryResult<()> {
    ensure_publication_schema_ready_on(conn)?;
    ensure_reconcile_schema_ready_on(conn)?;
    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if version < RECOVERY_SCHEMA_VERSION {
        return Err(RecoveryError::SchemaNotReady {
            actual: version,
            expected: RECOVERY_SCHEMA_VERSION,
        });
    }
    for table in REQUIRED_M5A_TABLES {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(RecoveryError::CorruptState(format!(
                "missing migration 018 table: {table}"
            )));
        }
    }
    Ok(())
}
