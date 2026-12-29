//! Destination-bound durable SQLite publication engine (#370 M3b).
//!
//! Builds directly on top of M3a (`sync::identity`, `sync::capture`,
//! `sync::blob`) and migration 016 (`sync_destinations`,
//! `sync_destination_writers`, `sync_writer_manifest_receipts`,
//! `sync_known_remote_blobs`, `sync_staged_generations`,
//! `sync_staged_objects`, `sync_staged_revisions`):
//! - Enforces destination binding, single active destination, per-destination
//!   synced state fingerprints, blocking destination switches while an
//!   unresolved stage exists, account checks, and epoch-stamped `BindingToken`
//!   validation so stale callbacks fail closed.
//! - Rejects `ProtectionMode::UnencryptedTestDraft` outside
//!   `PublicationRuntimeMode::OfflineSimulator`.
//! - Pins at most one in-flight generation per destination with exact manifest
//!   and chunk bytes, independent bounded-copy blob pins under
//!   `.sync-staging/blobs/` (never hard-linking mutable files, never sweeping
//!   unowned files, never loading all library blobs into RAM, and reading zero
//!   unchanged files on page turns), exact revision identities, rotation
//!   provenance, and exact included vocabulary review deltas.
//! - Snapshots atomically under WAL read isolation and performs all hashing,
//!   file pinning, and provider I/O outside SQLite write locks.
//! - Observes remote confirmation before retrying writes on resume, strictly
//!   verifies stored manifest bytes and full object coverage, and confirms ONLY
//!   after the manifest and every newly uploaded dependency are remotely
//!   confirmed with verified size and digest.
//! - Reconciles prior-writer staged generations on restore/rotation before
//!   abandoning, crediting already-confirmed reviews and edits exactly once.
//! - Abandons invalidated unpublished imports (including async blob failure
//!   with a pending manifest) without reusing generation numbers or retrying
//!   deleted bytes.
//! - Detects and recovers from remote writer forks (including relayed history
//!   from peers, skipped/abandoned slots occupied remotely, hidden competing
//!   generations failing closed when unavailable, divergent manifest digests,
//!   and racing conflicts) BEFORE comparing counters, merging, or publishing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use thiserror::Error;
use uuid::Uuid;

use crate::db::Db;
use crate::error::AppError;
use crate::sync::capture::{
    domain_as_str, list_dirty_revisions_on, load_replica_state_on, parse_domain,
    persist_replica_state_on, DirtyRevision,
};
use crate::sync::format::{
    check_blob_payload_allowed, decode_manifest, encode_writer_generation, next_generation,
    validate_merged_state_wire_invariants, BlobRef, FormatError, LibraryId, LibraryManifest,
    ObjectKey, ProtectionMode, Sha256Digest, MAX_WIRE_INT,
};
use crate::sync::identity::{
    ensure_or_rotate_identity, ensure_sync_schema_ready_on, load_local_state_opt_on,
    rotate_writer_identity_with, CaptureState, LocalSyncState,
};
use crate::sync::merge::{
    AuthoringPair, FieldRegister, LifecycleState, MergeError, ReplicaState, SyncDomain,
    VersionVector, WriterId,
};

use super::planner::{
    plan_publication_with_resolver_and_mode, reconstruct_generation_from_manifest_bytes,
    reconstruct_latest_complete_generation_with_bytes, stream_verify_and_optionally_copy_blob,
    validate_protection_mode_for_runtime, BlobPayloadSource, PublicationRuntimeMode, PublishError,
    ReconstructError,
};
use super::provider::{
    ConfirmationStatus, ObjectMeta, ProviderError, PutOutcome, SyncObjectProvider,
};

pub const PUBLICATION_SCHEMA_VERSION: i64 = 16;

const STAGING_BLOBS_REL_DIR: &str = ".sync-staging/blobs";
const MAX_PUBLISH_CYCLE_ITERATIONS: usize = 4;

const REQUIRED_M3B_TABLES: &[&str] = &[
    "sync_destinations",
    "sync_destination_writers",
    "sync_writer_manifest_receipts",
    "sync_known_remote_blobs",
    "sync_staged_generations",
    "sync_staged_objects",
    "sync_staged_revisions",
];

// -----------------------------------------------------------------------------
// Errors & Public Types
// -----------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum DurablePublishError {
    #[error("invalid destination {field}: {detail}")]
    InvalidDestination { field: &'static str, detail: String },
    #[error("publication database schema v{actual} requires v{expected}")]
    SchemaNotReady { actual: i64, expected: i64 },
    #[error("sync capture state {state:?} is not ready for publication")]
    CaptureNotReady { state: CaptureState },
    #[error("another destination ({provider}/{account_id}/{library_id}) is already active")]
    AnotherDestinationActive {
        provider: String,
        account_id: String,
        library_id: String,
    },
    #[error("another destination ({provider}/{account_id}/{library_id}) has an unresolved staged generation")]
    OtherDestinationHasUnresolvedStage {
        provider: String,
        account_id: String,
        library_id: String,
    },
    #[error("destination is paused ({status:?}): {reason}")]
    DestinationPaused {
        status: DestinationStatus,
        reason: String,
    },
    #[error("protection mode mismatch for destination: stored {stored:?}, requested {requested:?}")]
    ProtectionModeMismatch { stored: String, requested: String },
    #[error("stale or inactive destination binding: {reason}")]
    StaleBinding { reason: String },
    #[error("stale provider callback rejected: {reason}")]
    StaleCallback { reason: String },
    #[error("account mismatch for active destination: expected {expected:?}, observed {observed:?}")]
    AccountMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error("remote library uses unsupported format or protection mode at {object_key}: {detail}")]
    RemoteFormatUnsupported { object_key: String, detail: String },
    #[error("competing remote generation {object_key} is currently unavailable: {detail}")]
    CompetingGenerationUnavailable { object_key: String, detail: String },
    #[error("prior writer {writer_id} staged generation {generation} ({object_key}) is still pending remote fate; refusing to publish or discard until confirmed or failed")]
    PriorStagePendingResolution {
        writer_id: WriterId,
        generation: u64,
        object_key: String,
    },
    #[error("concurrent publication state change; retry required: {detail}")]
    ConcurrentStateChange { detail: String },
    #[error("publish cycle exceeded maximum retries without converging")]
    CycleRetryLimitExceeded,
    #[error("format error: {0}")]
    Format(#[from] FormatError),
    #[error("publish planner error: {0}")]
    Publish(#[from] PublishError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("reconstruction error: {0}")]
    Reconstruct(#[from] ReconstructError),
    #[error("merge error: {0}")]
    Merge(#[from] MergeError),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("application error: {0}")]
    App(#[from] AppError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt durable publication state: {0}")]
    CorruptState(String),
}

pub type DurablePublishResult<T> = Result<T, DurablePublishError>;

/// Globally unique sync destination identifier `(provider, account_id, library_id)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DestinationKey {
    pub provider: String,
    pub account_id: String,
    pub library_id: LibraryId,
}

impl DestinationKey {
    pub fn new(
        provider: impl Into<String>,
        account_id: impl Into<String>,
        library_id: LibraryId,
    ) -> DurablePublishResult<Self> {
        let provider = provider.into();
        let account_id = account_id.into();
        validate_provider_name(&provider)?;
        validate_account_id(&account_id)?;
        Ok(Self {
            provider,
            account_id,
            library_id,
        })
    }
}

fn validate_provider_name(raw: &str) -> DurablePublishResult<()> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(DurablePublishError::InvalidDestination {
            field: "provider",
            detail: format!("length {} outside 1..=64", bytes.len()),
        });
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        || !bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(DurablePublishError::InvalidDestination {
            field: "provider",
            detail: format!("{raw:?} must match [a-z0-9][a-z0-9_-]*"),
        });
    }
    Ok(())
}

fn validate_account_id(raw: &str) -> DurablePublishResult<()> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 256 {
        return Err(DurablePublishError::InvalidDestination {
            field: "account_id",
            detail: format!("length {} outside 1..=256", bytes.len()),
        });
    }
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err(DurablePublishError::InvalidDestination {
            field: "account_id",
            detail: "contains ASCII control characters".to_string(),
        });
    }
    Ok(())
}

/// Persisted status of a destination row in `sync_destinations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationStatus {
    Active,
    Disconnected,
    PausedUnsupported,
    PausedAccountMismatch,
}

impl DestinationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disconnected => "disconnected",
            Self::PausedUnsupported => "paused_unsupported",
            Self::PausedAccountMismatch => "paused_account_mismatch",
        }
    }

    pub fn parse(raw: &str) -> DurablePublishResult<Self> {
        match raw {
            "active" => Ok(Self::Active),
            "disconnected" => Ok(Self::Disconnected),
            "paused_unsupported" => Ok(Self::PausedUnsupported),
            "paused_account_mismatch" => Ok(Self::PausedAccountMismatch),
            other => Err(DurablePublishError::CorruptState(format!(
                "invalid destination status: {other}"
            ))),
        }
    }
}

/// Epoch-stamped capability token proving a caller or callback still belongs to
/// the currently active destination binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingToken {
    pub destination: DestinationKey,
    pub binding_epoch: u64,
}

/// Snapshot of one `sync_destinations` row for inspection and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationRecord {
    pub destination: DestinationKey,
    pub binding_epoch: u64,
    pub status: DestinationStatus,
    pub is_active: bool,
    pub protection_mode: String,
    pub pause_reason: Option<String>,
    pub updated_at: i64,
}

/// Asynchronous provider confirmation callback carrying the original binding
/// token, observed account identity, writer, generation, and object key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationCallback {
    pub token: BindingToken,
    pub observed_account_id: String,
    pub writer_id: WriterId,
    pub generation: u64,
    pub object_key: ObjectKey,
}

/// Result of reporting an observed provider account identity change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountChangeOutcome {
    NoActiveDestination,
    Unchanged,
    PausedMismatch {
        previous_account: String,
        observed_account: Option<String>,
    },
}

/// Summary of the currently pinned staged generation in SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedGenerationSummary {
    pub writer_id: WriterId,
    pub generation: u64,
    pub manifest_key: ObjectKey,
    pub manifest_digest: Sha256Digest,
    pub manifest_length: u64,
    pub staged_blobs: usize,
    pub staged_chunks: usize,
    pub staged_revisions: usize,
    pub reused_blobs: usize,
    pub reused_chunks: usize,
    pub status: String,
}

/// Result of pre-publish remote compatibility check and fork recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCheckOutcome {
    pub active_writer: WriterId,
    pub rotated_from: Option<WriterId>,
    pub fork_reason: Option<String>,
    pub merged_remote_generations: Vec<(WriterId, u64)>,
    pub abandoned_stale_staged_generation: Option<(WriterId, u64)>,
}

/// Result of local atomic staging or resuming an existing pinned generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageLocalOutcome {
    UpToDate,
    ResumedExisting(StagedGenerationSummary),
    StagedNew {
        summary: StagedGenerationSummary,
        abandoned_invalidated_generation: Option<u64>,
        pinned_blob_reads: usize,
    },
}

/// Result of pushing staged dependencies (blobs/chunks first, then manifest) to
/// the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadOutcome {
    NoStagedGeneration,
    AbandonedInvalidated {
        abandoned_generation: u64,
    },
    StagedAllDependenciesAndManifest {
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
    },
    NeedsRetry {
        writer_id: WriterId,
        generation: u64,
        failed_objects: usize,
        remaining_unstaged: usize,
    },
    GenerationConflict {
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
    },
}

/// Result of polling remote confirmation status and committing exact
/// acknowledgments once every required object is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmOutcome {
    NoStagedGeneration,
    PendingConfirmation {
        writer_id: WriterId,
        generation: u64,
        confirmed_objects: usize,
        total_objects: usize,
    },
    NeedsRetry {
        writer_id: WriterId,
        generation: u64,
        failed_objects: usize,
        unstaged_objects: usize,
    },
    GenerationConflict {
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
    },
    Confirmed {
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
        manifest_digest: Sha256Digest,
        cleared_revisions: usize,
        retained_newer_revisions: usize,
    },
}

/// High-level outcome of one full `publish_cycle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishCycleOutcome {
    UpToDate {
        remote_check: RemoteCheckOutcome,
    },
    PausedAmbiguousSiblings {
        remote_check: RemoteCheckOutcome,
    },
    StagedPendingConfirmation {
        remote_check: RemoteCheckOutcome,
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
        confirmed_objects: usize,
        total_objects: usize,
        pinned_blob_reads: usize,
        abandoned_generations: Vec<u64>,
    },
    NeedsRetry {
        remote_check: RemoteCheckOutcome,
        writer_id: WriterId,
        generation: u64,
        failed_objects: usize,
        pinned_blob_reads: usize,
        abandoned_generations: Vec<u64>,
    },
    Confirmed {
        remote_check: RemoteCheckOutcome,
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
        manifest_digest: Sha256Digest,
        cleared_revisions: usize,
        retained_newer_revisions: usize,
        pinned_blob_reads: usize,
        abandoned_generations: Vec<u64>,
    },
}

/// Per-writer durable tracking row from `sync_destination_writers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationWriterRecord {
    pub writer_id: WriterId,
    pub last_allocated_generation: u64,
    pub last_confirmed_generation: u64,
    pub last_confirmed_manifest_key: Option<ObjectKey>,
    pub last_confirmed_manifest_digest: Option<Sha256Digest>,
}

// -----------------------------------------------------------------------------
// Schema & Destination Binding Lifecycle
// -----------------------------------------------------------------------------

pub(crate) fn ensure_publication_schema_ready_on(conn: &Connection) -> DurablePublishResult<()> {
    ensure_sync_schema_ready_on(conn)?;
    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if version < PUBLICATION_SCHEMA_VERSION {
        return Err(DurablePublishError::SchemaNotReady {
            actual: version,
            expected: PUBLICATION_SCHEMA_VERSION,
        });
    }
    for table in REQUIRED_M3B_TABLES {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(DurablePublishError::CorruptState(format!(
                "missing migration 016 table: {table}"
            )));
        }
    }
    Ok(())
}

/// Deterministic content fingerprint of a normalized `ReplicaState` independent
/// of `(library_id, writer_id, generation)`, used per-destination to detect
/// whether that destination is behind current local state even if global
/// `sync_dirty_revisions` was cleared by another destination.
pub(crate) fn compute_state_fingerprint(state: &ReplicaState) -> DurablePublishResult<Sha256Digest> {
    let sentinel_lib = LibraryId::parse("state-fingerprint")?;
    let sentinel_writer = WriterId::from_uuid(Uuid::nil());
    let encoded = encode_writer_generation(&sentinel_lib, sentinel_writer, 1, state)?;
    Ok(encoded.manifest_digest)
}

pub(crate) fn replica_state_is_empty(state: &ReplicaState) -> bool {
    state.books.is_empty()
        && state.reading_states.is_empty()
        && state.highlights.is_empty()
        && state.bookmarks.is_empty()
        && state.vocab_words.is_empty()
        && state.collections.is_empty()
        && state.collection_memberships.is_empty()
        && state.chats.is_empty()
        && state.chat_messages.is_empty()
}

pub(crate) fn load_destination_on(
    conn: &Connection,
    dest: &DestinationKey,
) -> DurablePublishResult<Option<DestinationRecord>> {
    conn.query_row(
        "SELECT binding_epoch, status, is_active, protection_mode, pause_reason, updated_at
         FROM sync_destinations
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        },
    )
    .optional()?
    .map(|(epoch, status_raw, is_active, protection_mode, pause_reason, updated_at)| {
        let binding_epoch = u64::try_from(epoch)
            .map_err(|_| DurablePublishError::CorruptState("negative binding_epoch".into()))?;
        let status = DestinationStatus::parse(&status_raw)?;
        Ok(DestinationRecord {
            destination: dest.clone(),
            binding_epoch,
            status,
            is_active: is_active != 0,
            protection_mode,
            pause_reason,
            updated_at,
        })
    })
    .transpose()
}

pub(crate) fn load_active_destination_on(conn: &Connection) -> DurablePublishResult<Option<DestinationRecord>> {
    conn.query_row(
        "SELECT provider, account_id, library_id, binding_epoch, status, is_active,
                protection_mode, pause_reason, updated_at
         FROM sync_destinations
         WHERE is_active = 1
         LIMIT 1",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
            ))
        },
    )
    .optional()?
    .map(
        |(
            provider,
            account_id,
            library_raw,
            epoch,
            status_raw,
            is_active,
            protection_mode,
            pause_reason,
            updated_at,
        )| {
            let library_id = LibraryId::parse(library_raw)?;
            let destination = DestinationKey::new(provider, account_id, library_id)?;
            let binding_epoch = u64::try_from(epoch)
                .map_err(|_| DurablePublishError::CorruptState("negative binding_epoch".into()))?;
            let status = DestinationStatus::parse(&status_raw)?;
            Ok(DestinationRecord {
                destination,
                binding_epoch,
                status,
                is_active: is_active != 0,
                protection_mode,
                pause_reason,
                updated_at,
            })
        },
    )
    .transpose()
}

fn check_no_other_destination_stage_on(
    conn: &Connection,
    target: &DestinationKey,
) -> DurablePublishResult<()> {
    let other: Option<(String, String, String)> = conn
        .query_row(
            "SELECT provider, account_id, library_id
             FROM sync_staged_generations
             WHERE NOT (provider = ?1 AND account_id = ?2 AND library_id = ?3)
             LIMIT 1",
            params![target.provider, target.account_id, target.library_id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((provider, account_id, library_id)) = other {
        return Err(DurablePublishError::OtherDestinationHasUnresolvedStage {
            provider,
            account_id,
            library_id,
        });
    }
    Ok(())
}

/// Inspect the persisted destination record for `dest`, if any.
pub fn load_destination(
    db: &Db,
    dest: &DestinationKey,
) -> DurablePublishResult<Option<DestinationRecord>> {
    let conn = db.reader();
    ensure_publication_schema_ready_on(&conn)?;
    load_destination_on(&conn, dest)
}

/// Inspect the currently active destination record, if any.
pub fn load_active_destination(db: &Db) -> DurablePublishResult<Option<DestinationRecord>> {
    let conn = db.reader();
    ensure_publication_schema_ready_on(&conn)?;
    load_active_destination_on(&conn)
}

/// Inspect per-writer durable generation & receipt state for `(dest, writer_id)`.
pub fn load_destination_writer(
    db: &Db,
    dest: &DestinationKey,
    writer_id: WriterId,
) -> DurablePublishResult<Option<DestinationWriterRecord>> {
    let conn = db.reader();
    ensure_publication_schema_ready_on(&conn)?;
    conn.query_row(
        "SELECT last_allocated_generation, last_confirmed_generation,
                last_confirmed_manifest_key, last_confirmed_manifest_digest
         FROM sync_destination_writers
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
        params![
            dest.provider,
            dest.account_id,
            dest.library_id.as_str(),
            writer_id.to_string(),
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        },
    )
    .optional()?
    .map(|(alloc, conf, key_raw, digest_raw)| {
        let last_allocated_generation = u64::try_from(alloc)
            .map_err(|_| DurablePublishError::CorruptState("negative allocated generation".into()))?;
        let last_confirmed_generation = u64::try_from(conf)
            .map_err(|_| DurablePublishError::CorruptState("negative confirmed generation".into()))?;
        let last_confirmed_manifest_key = key_raw.map(|k| ObjectKey::parse(&k)).transpose()?;
        let last_confirmed_manifest_digest = digest_raw
            .map(|d| Sha256Digest::parse_canonical(&d))
            .transpose()?;
        Ok(DestinationWriterRecord {
            writer_id,
            last_allocated_generation,
            last_confirmed_generation,
            last_confirmed_manifest_key,
            last_confirmed_manifest_digest,
        })
    })
    .transpose()
}

/// Inspect the currently staged generation summary for `dest`, if any.
pub fn load_staged_generation_summary(
    db: &Db,
    dest: &DestinationKey,
) -> DurablePublishResult<Option<StagedGenerationSummary>> {
    let mut conn = db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    ensure_publication_schema_ready_on(&tx)?;
    let out = load_staged_generation_summary_on(&tx, dest)?;
    tx.commit()?;
    Ok(out)
}

pub(crate) fn load_staged_generation_summary_on(
    conn: &Connection,
    dest: &DestinationKey,
) -> DurablePublishResult<Option<StagedGenerationSummary>> {
    let Some((writer_raw, gen_i64, key_raw, digest_raw, len_i64, status)) = conn
        .query_row(
            "SELECT writer_id, generation, manifest_key, manifest_digest, manifest_length, status
             FROM sync_staged_generations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![dest.provider, dest.account_id, dest.library_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };

    let writer_id = WriterId::parse(&writer_raw)
        .map_err(|e| DurablePublishError::CorruptState(format!("staged writer_id: {e}")))?;
    let generation = u64::try_from(gen_i64)
        .map_err(|_| DurablePublishError::CorruptState("negative staged generation".into()))?;
    let manifest_key = ObjectKey::parse(&key_raw)?;
    let manifest_digest = Sha256Digest::parse_canonical(&digest_raw)?;
    let manifest_length = u64::try_from(len_i64)
        .map_err(|_| DurablePublishError::CorruptState("negative manifest_length".into()))?;

    let staged_blobs: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_staged_objects
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND object_kind = 'blob'",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| r.get(0),
    )?;
    let staged_chunks: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_staged_objects
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND object_kind = 'chunk'",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| r.get(0),
    )?;
    let staged_revisions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_staged_revisions
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
        |r| r.get(0),
    )?;

    Ok(Some(StagedGenerationSummary {
        writer_id,
        generation,
        manifest_key,
        manifest_digest,
        manifest_length,
        staged_blobs: staged_blobs.max(0) as usize,
        staged_chunks: staged_chunks.max(0) as usize,
        staged_revisions: staged_revisions.max(0) as usize,
        reused_blobs: 0,
        reused_chunks: 0,
        status,
    }))
}

pub(crate) fn check_not_aborted(abort_flag: Option<&AtomicBool>) -> DurablePublishResult<()> {
    if abort_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(DurablePublishError::StaleCallback {
            reason: "sync session invalidated before commit".to_string(),
        });
    }
    Ok(())
}

pub(crate) fn verify_active_binding_on(
    conn: &Connection,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
) -> DurablePublishResult<DestinationRecord> {
    ensure_publication_schema_ready_on(conn)?;
    let Some(active) = load_active_destination_on(conn)? else {
        return Err(DurablePublishError::StaleBinding {
            reason: "no active destination binding".to_string(),
        });
    };
    if active.destination != token.destination {
        return Err(DurablePublishError::StaleBinding {
            reason: format!(
                "active destination is {}/{}/{}, token targets {}/{}/{}",
                active.destination.provider,
                active.destination.account_id,
                active.destination.library_id,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id,
            ),
        });
    }
    if active.binding_epoch != token.binding_epoch {
        return Err(DurablePublishError::StaleBinding {
            reason: format!(
                "binding epoch mismatch: active={}, token={}",
                active.binding_epoch, token.binding_epoch
            ),
        });
    }
    if active.status != DestinationStatus::Active || !active.is_active {
        return Err(DurablePublishError::DestinationPaused {
            status: active.status,
            reason: active
                .pause_reason
                .clone()
                .unwrap_or_else(|| active.status.as_str().to_string()),
        });
    }
    let parsed_mode = ProtectionMode::parse(&active.protection_mode)?;
    validate_protection_mode_for_runtime(parsed_mode, runtime_mode)?;
    Ok(active)
}

/// Bind or reactivate one sync destination (`provider`, `account_id`,
/// `library_id`).
///
/// - Rejects `ProtectionMode::UnencryptedTestDraft` outside
///   `PublicationRuntimeMode::OfflineSimulator`.
/// - Enforces at most one active destination AND blocks switching to another
///   destination while any paused/disconnected destination holds an unresolved
///   staged generation (preventing overlapping stages from double-consuming
///   dirty revisions or review deltas).
/// - Idempotent across process restarts when the same destination is already
///   active (preserves its `binding_epoch` so staged work resumes cleanly).
/// - Reconnecting a previously disconnected destination increments
///   `binding_epoch` (invalidating pre-disconnect callbacks) and transitions
///   M3a `capture_state` from `Disconnected` back to `Active`.
pub fn bind_destination(
    db: &Db,
    destination: DestinationKey,
    protection_mode: ProtectionMode,
    runtime_mode: PublicationRuntimeMode,
) -> DurablePublishResult<BindingToken> {
    validate_protection_mode_for_runtime(protection_mode, runtime_mode)?;
    ensure_or_rotate_identity(db)?;
    let now = chrono::Utc::now().timestamp_millis();

    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_publication_schema_ready_on(&tx)?;

    let local_state = load_local_state_opt_on(&tx)?
        .ok_or_else(|| DurablePublishError::CorruptState("sync_local_state missing".into()))?;

    if let Some(active) = load_active_destination_on(&tx)? {
        if active.destination != destination {
            return Err(DurablePublishError::AnotherDestinationActive {
                provider: active.destination.provider,
                account_id: active.destination.account_id,
                library_id: active.destination.library_id.as_str().to_string(),
            });
        }
    }
    check_no_other_destination_stage_on(&tx, &destination)?;

    let existing = load_destination_on(&tx, &destination)?;
    let binding_epoch = match existing {
        Some(row) => {
            if row.protection_mode != protection_mode.as_str() {
                return Err(DurablePublishError::ProtectionModeMismatch {
                    stored: row.protection_mode,
                    requested: protection_mode.as_str().to_string(),
                });
            }
            match row.status {
                DestinationStatus::Active if row.is_active => {
                    if local_state.capture_state != CaptureState::Active {
                        return Err(DurablePublishError::CaptureNotReady {
                            state: local_state.capture_state,
                        });
                    }
                    row.binding_epoch
                }
                DestinationStatus::Disconnected => {
                    if !matches!(
                        local_state.capture_state,
                        CaptureState::Active | CaptureState::Disconnected
                    ) {
                        return Err(DurablePublishError::CaptureNotReady {
                            state: local_state.capture_state,
                        });
                    }
                    let next_epoch = row
                        .binding_epoch
                        .checked_add(1)
                        .ok_or_else(|| DurablePublishError::CorruptState("binding_epoch overflow".into()))?;
                    tx.execute(
                        "UPDATE sync_destinations
                         SET binding_epoch = ?1, status = 'active', is_active = 1,
                             pause_reason = NULL, updated_at = ?2
                         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
                        params![
                            next_epoch as i64,
                            now,
                            destination.provider,
                            destination.account_id,
                            destination.library_id.as_str(),
                        ],
                    )?;
                    if local_state.capture_state == CaptureState::Disconnected {
                        tx.execute(
                            "UPDATE sync_local_state SET capture_state = 'active', updated_at = ?1 WHERE id = 1",
                            params![now],
                        )?;
                    }
                    next_epoch
                }
                status @ (DestinationStatus::PausedUnsupported
                | DestinationStatus::PausedAccountMismatch
                | DestinationStatus::Active) => {
                    return Err(DurablePublishError::DestinationPaused {
                        status,
                        reason: row
                            .pause_reason
                            .unwrap_or_else(|| status.as_str().to_string()),
                    });
                }
            }
        }
        None => {
            if local_state.capture_state != CaptureState::Active {
                return Err(DurablePublishError::CaptureNotReady {
                    state: local_state.capture_state,
                });
            }
            tx.execute(
                "INSERT INTO sync_destinations
                   (provider, account_id, library_id, binding_epoch, status, is_active,
                    protection_mode, pause_reason, last_synced_state_digest, updated_at)
                 VALUES (?1, ?2, ?3, 1, 'active', 1, ?4, NULL, NULL, ?5)",
                params![
                    destination.provider,
                    destination.account_id,
                    destination.library_id.as_str(),
                    protection_mode.as_str(),
                    now,
                ],
            )?;
            1
        }
    };

    tx.commit()?;
    Ok(BindingToken {
        destination,
        binding_epoch,
    })
}

/// Disconnect the currently active destination, incrementing `binding_epoch` to
/// invalidate any in-flight callbacks while keeping local history recording
/// (`CaptureState::Disconnected`) and leaving local and remote data intact.
pub fn disconnect_destination(db: &Db, token: &BindingToken) -> DurablePublishResult<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_publication_schema_ready_on(&tx)?;

    let Some(active) = load_active_destination_on(&tx)? else {
        return Err(DurablePublishError::StaleBinding {
            reason: "no active destination to disconnect".to_string(),
        });
    };
    if active.destination != token.destination || active.binding_epoch != token.binding_epoch {
        return Err(DurablePublishError::StaleBinding {
            reason: "disconnect token does not match active binding".to_string(),
        });
    }

    let next_epoch = active
        .binding_epoch
        .checked_add(1)
        .ok_or_else(|| DurablePublishError::CorruptState("binding_epoch overflow".into()))?;
    tx.execute(
        "UPDATE sync_destinations
         SET binding_epoch = ?1, status = 'disconnected', is_active = 0,
             pause_reason = NULL, updated_at = ?2
         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
        params![
            next_epoch as i64,
            now,
            active.destination.provider,
            active.destination.account_id,
            active.destination.library_id.as_str(),
        ],
    )?;

    if let Some(local) = load_local_state_opt_on(&tx)? {
        if local.capture_state == CaptureState::Active {
            tx.execute(
                "UPDATE sync_local_state SET capture_state = 'disconnected', updated_at = ?1 WHERE id = 1",
                params![now],
            )?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Disconnect a destination that the active worker already paused
/// (`PausedAccountMismatch` or `PausedUnsupported`) when no active destination
/// has superseded it. Fails closed with `StaleBinding` if any destination is
/// active or if this destination row has a different status or older epoch.
pub(crate) fn disconnect_paused_destination(
    db: &Db,
    token: &BindingToken,
) -> DurablePublishResult<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_publication_schema_ready_on(&tx)?;

    if load_active_destination_on(&tx)?.is_some() {
        return Err(DurablePublishError::StaleBinding {
            reason: "cannot disconnect paused destination while an active destination exists"
                .to_string(),
        });
    }

    let Some(row) = load_destination_on(&tx, &token.destination)? else {
        return Err(DurablePublishError::StaleBinding {
            reason: "destination does not exist".to_string(),
        });
    };
    if row.is_active || row.binding_epoch < token.binding_epoch {
        return Err(DurablePublishError::StaleBinding {
            reason: "paused destination state superseded or invalid".to_string(),
        });
    }
    if row.status == DestinationStatus::Disconnected {
        tx.commit()?;
        return Ok(());
    }
    if !matches!(
        row.status,
        DestinationStatus::PausedAccountMismatch | DestinationStatus::PausedUnsupported
    ) {
        return Err(DurablePublishError::StaleBinding {
            reason: format!(
                "destination status {:?} cannot be disconnected as paused",
                row.status
            ),
        });
    }
    if token.binding_epoch.checked_add(1) != Some(row.binding_epoch) {
        return Err(DurablePublishError::StaleBinding {
            reason: format!(
                "paused destination epoch {} does not match immediate pause from token epoch {}",
                row.binding_epoch, token.binding_epoch
            ),
        });
    }

    let next_epoch = row
        .binding_epoch
        .checked_add(1)
        .ok_or_else(|| DurablePublishError::CorruptState("binding_epoch overflow".into()))?;
    tx.execute(
        "UPDATE sync_destinations
         SET binding_epoch = ?1, status = 'disconnected', is_active = 0,
             pause_reason = NULL, updated_at = ?2
         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5
           AND is_active = 0 AND binding_epoch = ?6",
        params![
            next_epoch as i64,
            now,
            row.destination.provider,
            row.destination.account_id,
            row.destination.library_id.as_str(),
            row.binding_epoch as i64,
        ],
    )?;

    if let Some(local) = load_local_state_opt_on(&tx)? {
        if local.capture_state == CaptureState::Active {
            tx.execute(
                "UPDATE sync_local_state SET capture_state = 'disconnected', updated_at = ?1 WHERE id = 1",
                params![now],
            )?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Explicitly discard a purely local, never-submitted staged generation on a
/// paused or disconnected destination (recording an `'abandoned'` receipt so
/// its generation number is never reused and removing only its owned pins)
/// before switching to a different destination.
///
/// Fails closed with `PriorStagePendingResolution` whenever the staged
/// manifest was ever submitted or attempted against the provider (or marked
/// conflicted), preserving staged rows, pins, and unsent edits until the
/// original destination resolves the stage against the provider.
pub fn abandon_paused_staged_generation(
    db: &Db,
    destination: &DestinationKey,
) -> DurablePublishResult<Option<u64>> {
    let now = chrono::Utc::now().timestamp_millis();
    let (abandoned_gen, retired_pins) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_publication_schema_ready_on(&tx)?;
        let Some(row) = load_destination_on(&tx, destination)? else {
            return Err(DurablePublishError::StaleBinding {
                reason: "destination does not exist".to_string(),
            });
        };
        if row.is_active {
            return Err(DurablePublishError::StaleBinding {
                reason: "cannot discard stage on an active destination; disconnect or pause first"
                    .to_string(),
            });
        }
        let Some(staged) = load_staged_generation_summary_on(&tx, destination)? else {
            tx.commit()?;
            return Ok(None);
        };
        let manifest_upload_state: Option<String> = tx
            .query_row(
                "SELECT upload_state FROM sync_staged_objects
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND object_kind = 'manifest' AND object_key = ?4",
                params![
                    destination.provider,
                    destination.account_id,
                    destination.library_id.as_str(),
                    staged.manifest_key.as_str(),
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(manifest_upload_state) = manifest_upload_state else {
            return Err(DurablePublishError::CorruptState(
                "staged generation missing manifest row in sync_staged_objects".to_string(),
            ));
        };
        if staged.status == "conflicted" || manifest_upload_state != "not_started" {
            return Err(DurablePublishError::PriorStagePendingResolution {
                writer_id: staged.writer_id,
                generation: staged.generation,
                object_key: staged.manifest_key.as_str(),
            });
        }
        record_abandoned_receipt_in_tx(
            &tx,
            destination,
            staged.writer_id,
            staged.generation,
            &staged.manifest_key,
            &staged.manifest_digest,
            now,
        )?;
        let retired = delete_staged_rows_in_tx(&tx, destination)?;
        tx.commit()?;
        (Some(staged.generation), retired)
    };
    remove_owned_pinned_files(&db.data_dir, &retired_pins);
    Ok(abandoned_gen)
}

/// React to an observed provider account sign-out or switch.
///
/// Pauses the active binding and increments `binding_epoch` so outstanding
/// callbacks cannot confirm or redirect work onto another account, while
/// leaving local library data and local history capture intact.
pub fn handle_account_change(
    db: &Db,
    provider: &str,
    observed_account_id: Option<&str>,
) -> DurablePublishResult<AccountChangeOutcome> {
    validate_provider_name(provider)?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_publication_schema_ready_on(&tx)?;

    let Some(active) = load_active_destination_on(&tx)? else {
        return Ok(AccountChangeOutcome::NoActiveDestination);
    };
    if active.destination.provider != provider {
        return Ok(AccountChangeOutcome::NoActiveDestination);
    }
    if observed_account_id == Some(active.destination.account_id.as_str()) {
        return Ok(AccountChangeOutcome::Unchanged);
    }

    let next_epoch = active
        .binding_epoch
        .checked_add(1)
        .ok_or_else(|| DurablePublishError::CorruptState("binding_epoch overflow".into()))?;
    let reason = match observed_account_id {
        Some(other) => format!(
            "provider account changed from {:?} to {:?}",
            active.destination.account_id, other
        ),
        None => format!(
            "provider account {:?} signed out",
            active.destination.account_id
        ),
    };
    tx.execute(
        "UPDATE sync_destinations
         SET binding_epoch = ?1, status = 'paused_account_mismatch', is_active = 0,
             pause_reason = ?2, updated_at = ?3
         WHERE provider = ?4 AND account_id = ?5 AND library_id = ?6",
        params![
            next_epoch as i64,
            reason,
            now,
            active.destination.provider,
            active.destination.account_id,
            active.destination.library_id.as_str(),
        ],
    )?;

    tx.commit()?;
    Ok(AccountChangeOutcome::PausedMismatch {
        previous_account: active.destination.account_id,
        observed_account: observed_account_id.map(str::to_string),
    })
}

/// Pause ONLY the exact `(provider, account_id, library_id, binding_epoch)`
/// binding when an account sign-out or switch is observed for that session.
/// Returns `Ok(true)` if the exact active binding was paused and its
/// `binding_epoch` incremented, or `Ok(false)` if the token was already
/// superseded, paused, or disconnected — guaranteeing a stale callback can
/// never pause a newer session or binding.
pub fn pause_binding_for_account_change(
    db: &Db,
    token: &BindingToken,
    observed_account_id: Option<&str>,
) -> DurablePublishResult<bool> {
    if observed_account_id == Some(token.destination.account_id.as_str()) {
        return Ok(false);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_publication_schema_ready_on(&tx)?;

    let Some(row) = load_destination_on(&tx, &token.destination)? else {
        tx.commit()?;
        return Ok(false);
    };
    if !row.is_active || row.binding_epoch != token.binding_epoch {
        tx.commit()?;
        return Ok(false);
    }

    let next_epoch = row
        .binding_epoch
        .checked_add(1)
        .ok_or_else(|| DurablePublishError::CorruptState("binding_epoch overflow".into()))?;
    let reason = match observed_account_id {
        Some(_) => "provider account mismatch detected for active binding".to_string(),
        None => "provider account signed out for active binding".to_string(),
    };
    let updated = tx.execute(
        "UPDATE sync_destinations
         SET binding_epoch = ?1, status = 'paused_account_mismatch', is_active = 0,
             pause_reason = ?2, updated_at = ?3
         WHERE provider = ?4 AND account_id = ?5 AND library_id = ?6
           AND binding_epoch = ?7 AND is_active = 1",
        params![
            next_epoch as i64,
            reason,
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            token.binding_epoch as i64,
        ],
    )?;
    tx.commit()?;
    Ok(updated > 0)
}

/// Resume a destination paused due to account mismatch ONLY when the observed
/// provider account matches the bound `destination.account_id` again and no
/// other destination holds an unresolved stage.
pub fn resume_destination_if_account_matches(
    db: &Db,
    destination: &DestinationKey,
    observed_account_id: &str,
    runtime_mode: PublicationRuntimeMode,
) -> DurablePublishResult<BindingToken> {
    if observed_account_id != destination.account_id {
        return Err(DurablePublishError::AccountMismatch {
            expected: destination.account_id.clone(),
            observed: Some(observed_account_id.to_string()),
        });
    }
    ensure_or_rotate_identity(db)?;
    let now = chrono::Utc::now().timestamp_millis();

    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_publication_schema_ready_on(&tx)?;

    if let Some(active) = load_active_destination_on(&tx)? {
        if active.destination != *destination {
            return Err(DurablePublishError::AnotherDestinationActive {
                provider: active.destination.provider,
                account_id: active.destination.account_id,
                library_id: active.destination.library_id.as_str().to_string(),
            });
        }
    }
    check_no_other_destination_stage_on(&tx, destination)?;

    let Some(row) = load_destination_on(&tx, destination)? else {
        return Err(DurablePublishError::StaleBinding {
            reason: "destination does not exist".to_string(),
        });
    };
    let mode = ProtectionMode::parse(&row.protection_mode)?;
    validate_protection_mode_for_runtime(mode, runtime_mode)?;
    if row.status != DestinationStatus::PausedAccountMismatch {
        return Err(DurablePublishError::DestinationPaused {
            status: row.status,
            reason: row
                .pause_reason
                .unwrap_or_else(|| "destination is not paused for account mismatch".to_string()),
        });
    }

    let next_epoch = row
        .binding_epoch
        .checked_add(1)
        .ok_or_else(|| DurablePublishError::CorruptState("binding_epoch overflow".into()))?;
    tx.execute(
        "UPDATE sync_destinations
         SET binding_epoch = ?1, status = 'active', is_active = 1,
             pause_reason = NULL, updated_at = ?2
         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
        params![
            next_epoch as i64,
            now,
            destination.provider,
            destination.account_id,
            destination.library_id.as_str(),
        ],
    )?;

    tx.commit()?;
    Ok(BindingToken {
        destination: destination.clone(),
        binding_epoch: next_epoch,
    })
}

// -----------------------------------------------------------------------------
// Remote Blob Verification, Staged Integrity & Pin Custody Helpers
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StagedObjectRow {
    object_key: ObjectKey,
    object_kind: String,
    digest: Sha256Digest,
    byte_length: u64,
    payload_bytes: Option<Vec<u8>>,
    pinned_rel_path: Option<String>,
    upload_state: String,
}

#[derive(Debug, Clone)]
struct StagedRevisionRow {
    domain: SyncDomain,
    entity_id: String,
    secondary_id: String,
    field: String,
    writer_id: WriterId,
    counter: u64,
    revision_seq: u64,
    included_review_delta: u64,
    reissued_writer_id: Option<WriterId>,
    reissued_counter: Option<u64>,
    reissued_revision_seq: Option<u64>,
    had_newer_edit_at_rotation: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct VerifiedRemoteBranch {
    pub(crate) writer_id: WriterId,
    pub(crate) generation: u64,
    pub(crate) manifest_key: ObjectKey,
    pub(crate) manifest_digest: Sha256Digest,
    pub(crate) manifest_bytes: Vec<u8>,
    pub(crate) state: ReplicaState,
    pub(crate) verified_blobs: Vec<(Sha256Digest, u64, ObjectKey)>,
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedDirectFork {
    pub(crate) old_writer: WriterId,
    pub(crate) reason: String,
    pub(crate) branches: Vec<VerifiedRemoteBranch>,
    pub(crate) rescued_shadowed_conflict: bool,
}

#[derive(Debug)]
pub(crate) struct PlannedRemoteCheck {
    pub(crate) active_writer: WriterId,
    pub(crate) direct_fork: Option<PlannedDirectFork>,
    pub(crate) prior_writer_branches: Vec<VerifiedRemoteBranch>,
    pub(crate) abandoned_stale_staged_generation: Option<(WriterId, u64)>,
    pub(crate) dedup_listed: BTreeMap<ObjectKey, ObjectMeta>,
    pub(crate) fetched_manifest_bytes: BTreeMap<ObjectKey, Vec<u8>>,
    pub(crate) transient_peer_manifests: BTreeMap<ObjectKey, String>,
}

fn validate_pinned_rel_path(rel: &str) -> DurablePublishResult<()> {
    let Some(name) = rel.strip_prefix(".sync-staging/blobs/") else {
        return Err(DurablePublishError::CorruptState(format!(
            "invalid pinned blob path: {rel:?}"
        )));
    };
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || Path::new(rel).is_absolute()
        || !(name.starts_with("pin-") && name.ends_with(".blob"))
    {
        return Err(DurablePublishError::CorruptState(format!(
            "invalid pinned blob filename: {rel:?}"
        )));
    }
    Ok(())
}

/// Delete ONLY the exact pinned blob files owned by a retired or failed stage;
/// never sweeps unrelated files or concurrent pins from `.sync-staging/blobs/`.
pub(crate) fn remove_owned_pinned_files(data_dir: &Path, rel_paths: &[String]) {
    for rel in rel_paths {
        if validate_pinned_rel_path(rel).is_ok() {
            let _ = fs::remove_file(data_dir.join(rel));
        }
    }
}

/// Check whether `blob_ref` is already remotely confirmed on `provider` with
/// exact matching `(byte_length, digest)` — consulting `head` first and falling
/// back to `confirmation_status == Confirmed` when `head` is temporarily hidden
/// under partial visibility. Never trusts `Staged`, `Failed`, or `Missing`.
pub(crate) fn is_blob_remotely_confirmed<P: SyncObjectProvider>(
    provider: &P,
    blob_ref: &BlobRef,
) -> DurablePublishResult<bool> {
    if let Some(meta) = provider.head(&blob_ref.object_key)? {
        verify_blob_remote_meta(blob_ref, &meta)?;
        return Ok(true);
    }
    match provider.confirmation_status(&blob_ref.object_key)? {
        ConfirmationStatus::Confirmed { meta } => {
            verify_blob_remote_meta(blob_ref, &meta)?;
            Ok(true)
        }
        ConfirmationStatus::Missing
        | ConfirmationStatus::Staged { .. }
        | ConfirmationStatus::Failed { .. } => Ok(false),
    }
}

fn verify_blob_remote_meta(blob_ref: &BlobRef, meta: &ObjectMeta) -> DurablePublishResult<()> {
    if meta.byte_length != blob_ref.byte_length {
        return Err(DurablePublishError::Format(
            FormatError::ByteLengthMismatch {
                object_key: blob_ref.object_key.as_str(),
                expected: blob_ref.byte_length,
                actual: meta.byte_length,
            },
        ));
    }
    if meta.digest != blob_ref.digest {
        return Err(DurablePublishError::Format(FormatError::DigestMismatch {
            object_key: blob_ref.object_key.as_str(),
            expected: blob_ref.digest.as_prefixed_str(),
            actual: meta.digest.as_prefixed_str(),
        }));
    }
    Ok(())
}

fn load_staged_objects_on(
    conn: &Connection,
    dest: &DestinationKey,
) -> DurablePublishResult<Vec<StagedObjectRow>> {
    let mut stmt = conn.prepare(
        "SELECT object_key, object_kind, digest, byte_length, payload_bytes,
                pinned_rel_path, upload_state
         FROM sync_staged_objects
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
         ORDER BY
           CASE object_kind WHEN 'blob' THEN 0 WHEN 'chunk' THEN 1 ELSE 2 END ASC,
           object_key ASC",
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
                    r.get::<_, Option<Vec<u8>>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (key_raw, object_kind, digest_raw, len_i64, payload_bytes, pinned_rel_path, upload_state) in
        rows
    {
        let object_key = ObjectKey::parse(&key_raw)?;
        let digest = Sha256Digest::parse_canonical(&digest_raw)?;
        let byte_length = u64::try_from(len_i64)
            .map_err(|_| DurablePublishError::CorruptState("negative staged byte_length".into()))?;
        out.push(StagedObjectRow {
            object_key,
            object_kind,
            digest,
            byte_length,
            payload_bytes,
            pinned_rel_path,
            upload_state,
        });
    }
    Ok(out)
}

fn load_staged_revisions_on(
    conn: &Connection,
    dest: &DestinationKey,
) -> DurablePublishResult<Vec<StagedRevisionRow>> {
    let mut stmt = conn.prepare(
        "SELECT domain, entity_id, secondary_id, field, writer_id, counter,
                revision_seq, included_review_delta, reissued_writer_id,
                reissued_counter, reissued_revision_seq, had_newer_edit_at_rotation
         FROM sync_staged_revisions
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
         ORDER BY revision_seq ASC, domain ASC, entity_id ASC, secondary_id ASC, field ASC",
    )?;
    let rows = stmt
        .query_map(
            params![dest.provider, dest.account_id, dest.library_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, i64>(11)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (
        d_raw,
        entity_id,
        secondary_id,
        field,
        w_raw,
        c_i64,
        seq_i64,
        delta_i64,
        rew_raw,
        rec_i64,
        reseq_i64,
        newer_flag,
    ) in rows
    {
        let domain = parse_domain(&d_raw)?;
        let writer_id = WriterId::parse(&w_raw)
            .map_err(|e| DurablePublishError::CorruptState(format!("staged rev writer: {e}")))?;
        let reissued_writer_id = rew_raw
            .map(|w| {
                WriterId::parse(&w)
                    .map_err(|e| DurablePublishError::CorruptState(format!("reissued writer: {e}")))
            })
            .transpose()?;
        let reissued_counter = rec_i64
            .map(|c| {
                u64::try_from(c)
                    .map_err(|_| DurablePublishError::CorruptState("negative reissued counter".into()))
            })
            .transpose()?;
        let reissued_revision_seq = reseq_i64
            .map(|s| {
                u64::try_from(s)
                    .map_err(|_| DurablePublishError::CorruptState("negative reissued seq".into()))
            })
            .transpose()?;

        out.push(StagedRevisionRow {
            domain,
            entity_id,
            secondary_id,
            field,
            writer_id,
            counter: u64::try_from(c_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative staged counter".into()))?,
            revision_seq: u64::try_from(seq_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative staged seq".into()))?,
            included_review_delta: u64::try_from(delta_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative staged delta".into()))?,
            reissued_writer_id,
            reissued_counter,
            reissued_revision_seq,
            had_newer_edit_at_rotation: newer_flag != 0,
        });
    }
    Ok(out)
}

/// Strictly verify local SQLite staging integrity before uploading or
/// acknowledging a staged generation. Fails closed on tampered `manifest_bytes`,
/// empty or missing `sync_staged_objects`, digest/length mismatches, or any
/// manifest chunk/blob lacking either a staged object or verified prior receipt.
fn verify_staged_generation_integrity(
    conn: &Connection,
    dest: &DestinationKey,
    runtime_mode: PublicationRuntimeMode,
    staged: &StagedGenerationSummary,
    manifest_bytes: &[u8],
    objects: &[StagedObjectRow],
) -> DurablePublishResult<LibraryManifest> {
    if objects.is_empty() {
        return Err(DurablePublishError::CorruptState(
            "staged generation has zero sync_staged_objects rows".to_string(),
        ));
    }

    let actual_manifest_meta = ObjectMeta::from_bytes(manifest_bytes);
    if actual_manifest_meta.byte_length != staged.manifest_length
        || actual_manifest_meta.digest != staged.manifest_digest
    {
        return Err(DurablePublishError::CorruptState(format!(
            "stored manifest_bytes mismatch for {}: expected {} ({} bytes), got {} ({} bytes)",
            staged.manifest_key,
            staged.manifest_digest,
            staged.manifest_length,
            actual_manifest_meta.digest,
            actual_manifest_meta.byte_length
        )));
    }

    let manifest = decode_manifest(
        &dest.library_id,
        Some(staged.writer_id),
        &staged.manifest_key,
        manifest_bytes,
    )
    .map_err(|e| DurablePublishError::CorruptState(format!("corrupt staged manifest: {e}")))?;
    if manifest.generation != staged.generation {
        return Err(DurablePublishError::CorruptState(format!(
            "staged manifest generation {} does not match row {}",
            manifest.generation, staged.generation
        )));
    }
    validate_protection_mode_for_runtime(manifest.protection_mode, runtime_mode)?;

    let mut manifest_rows = 0usize;
    let mut staged_chunk_map: BTreeMap<ObjectKey, (Sha256Digest, u64)> = BTreeMap::new();
    let mut staged_blob_map: BTreeMap<Sha256Digest, (ObjectKey, u64)> = BTreeMap::new();

    for obj in objects {
        match obj.object_kind.as_str() {
            "manifest" => {
                manifest_rows += 1;
                if obj.object_key != staged.manifest_key
                    || obj.digest != staged.manifest_digest
                    || obj.byte_length != staged.manifest_length
                {
                    return Err(DurablePublishError::CorruptState(
                        "staged manifest object row does not match sync_staged_generations"
                            .to_string(),
                    ));
                }
            }
            "chunk" => {
                let bytes = obj.payload_bytes.as_deref().ok_or_else(|| {
                    DurablePublishError::CorruptState("staged chunk missing payload_bytes".into())
                })?;
                let actual = ObjectMeta::from_bytes(bytes);
                if actual.byte_length != obj.byte_length || actual.digest != obj.digest {
                    return Err(DurablePublishError::CorruptState(format!(
                        "staged chunk payload_bytes mismatch for {}",
                        obj.object_key
                    )));
                }
                staged_chunk_map.insert(
                    obj.object_key.clone(),
                    (obj.digest.clone(), obj.byte_length),
                );
            }
            "blob" => {
                let rel = obj.pinned_rel_path.as_deref().ok_or_else(|| {
                    DurablePublishError::CorruptState("staged blob missing pinned_rel_path".into())
                })?;
                validate_pinned_rel_path(rel)?;
                staged_blob_map.insert(
                    obj.digest.clone(),
                    (obj.object_key.clone(), obj.byte_length),
                );
            }
            other => {
                return Err(DurablePublishError::CorruptState(format!(
                    "unexpected staged object_kind: {other}"
                )));
            }
        }
    }

    if manifest_rows != 1 {
        return Err(DurablePublishError::CorruptState(format!(
            "expected exactly 1 staged manifest object row, found {manifest_rows}"
        )));
    }

    // Load previously confirmed manifest chunks for `(dest, staged.writer_id)`.
    let prev_confirmed_chunks: BTreeSet<(ObjectKey, Sha256Digest, u64)> = {
        let prev_row: Option<(Option<String>, Option<Vec<u8>>)> = conn
            .query_row(
                "SELECT last_confirmed_manifest_key, last_confirmed_manifest_bytes
                 FROM sync_destination_writers
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
                params![
                    dest.provider,
                    dest.account_id,
                    dest.library_id.as_str(),
                    staged.writer_id.to_string(),
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match prev_row {
            Some((Some(k_raw), Some(b_raw))) => {
                let k = ObjectKey::parse(&k_raw)?;
                let prev = decode_manifest(&dest.library_id, Some(staged.writer_id), &k, &b_raw)
                    .map_err(|e| {
                        DurablePublishError::CorruptState(format!(
                            "corrupt last_confirmed_manifest_bytes: {e}"
                        ))
                    })?;
                prev.chunks
                    .all_refs()
                    .into_iter()
                    .map(|(_, _, r)| (r.object_key.clone(), r.digest.clone(), r.byte_length))
                    .collect()
            }
            _ => BTreeSet::new(),
        }
    };

    // Every chunk referenced by `manifest` MUST be either in `sync_staged_objects`
    // or already confirmed in `last_confirmed_manifest_bytes`.
    let mut manifest_chunk_keys = BTreeSet::new();
    for (_, _, chunk_ref) in manifest.chunks.all_refs() {
        manifest_chunk_keys.insert(chunk_ref.object_key.clone());
        if let Some((d, len)) = staged_chunk_map.get(&chunk_ref.object_key) {
            if *d != chunk_ref.digest || *len != chunk_ref.byte_length {
                return Err(DurablePublishError::CorruptState(format!(
                    "staged chunk {} metadata differs from manifest",
                    chunk_ref.object_key
                )));
            }
        } else if !prev_confirmed_chunks.contains(&(
            chunk_ref.object_key.clone(),
            chunk_ref.digest.clone(),
            chunk_ref.byte_length,
        )) {
            return Err(DurablePublishError::CorruptState(format!(
                "manifest chunk {} is neither staged nor previously confirmed",
                chunk_ref.object_key
            )));
        }
    }
    for key in staged_chunk_map.keys() {
        if !manifest_chunk_keys.contains(key) {
            return Err(DurablePublishError::CorruptState(format!(
                "stray staged chunk {key} is not referenced by staged manifest"
            )));
        }
    }

    // Every blob referenced by `manifest` MUST be either in `sync_staged_objects`
    // or in `sync_known_remote_blobs` with exact matching byte_length.
    let known_blobs: BTreeMap<Sha256Digest, u64> = {
        let mut map = BTreeMap::new();
        let mut stmt = conn.prepare(
            "SELECT digest, byte_length FROM sync_known_remote_blobs
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        )?;
        let rows = stmt
            .query_map(
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for (d_raw, len_i64) in rows {
            let d = Sha256Digest::parse_canonical(&d_raw)?;
            let len = u64::try_from(len_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative known blob len".into()))?;
            map.insert(d, len);
        }
        map
    };

    let mut manifest_blob_digests = BTreeSet::new();
    for blob_ref in &manifest.blobs {
        manifest_blob_digests.insert(blob_ref.digest.clone());
        if let Some((k, len)) = staged_blob_map.get(&blob_ref.digest) {
            if *k != blob_ref.object_key || *len != blob_ref.byte_length {
                return Err(DurablePublishError::CorruptState(format!(
                    "staged blob {} metadata differs from manifest",
                    blob_ref.object_key
                )));
            }
        } else if known_blobs.get(&blob_ref.digest) != Some(&blob_ref.byte_length) {
            return Err(DurablePublishError::CorruptState(format!(
                "manifest blob {} is neither staged nor in sync_known_remote_blobs",
                blob_ref.object_key
            )));
        }
    }
    for digest in staged_blob_map.keys() {
        if !manifest_blob_digests.contains(digest) {
            return Err(DurablePublishError::CorruptState(format!(
                "stray staged blob {digest} is not referenced by staged manifest"
            )));
        }
    }

    Ok(manifest)
}

pub(crate) fn delete_staged_rows_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
) -> DurablePublishResult<Vec<String>> {
    let retired_pins: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT pinned_rel_path FROM sync_staged_objects
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND pinned_rel_path IS NOT NULL",
        )?;
        let rows = stmt
            .query_map(
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    tx.execute(
        "DELETE FROM sync_staged_revisions
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
    )?;
    tx.execute(
        "DELETE FROM sync_staged_objects
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
    )?;
    tx.execute(
        "DELETE FROM sync_staged_generations
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        params![dest.provider, dest.account_id, dest.library_id.as_str()],
    )?;
    Ok(retired_pins)
}

pub(crate) fn record_abandoned_receipt_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    writer_id: WriterId,
    generation: u64,
    manifest_key: &ObjectKey,
    manifest_digest: &Sha256Digest,
    now: i64,
) -> DurablePublishResult<()> {
    tx.execute(
        "INSERT INTO sync_writer_manifest_receipts
           (provider, account_id, library_id, writer_id, generation, manifest_key,
            manifest_digest, receipt_kind, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'abandoned', ?8)
         ON CONFLICT(provider, account_id, library_id, writer_id, generation) DO NOTHING",
        params![
            dest.provider,
            dest.account_id,
            dest.library_id.as_str(),
            writer_id.to_string(),
            generation as i64,
            manifest_key.as_str(),
            manifest_digest.as_prefixed_str(),
            now,
        ],
    )?;
    Ok(())
}

pub(crate) fn record_remote_blobs_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    blobs: &[(Sha256Digest, u64, ObjectKey)],
    now: i64,
) -> DurablePublishResult<()> {
    for (digest, byte_length, key) in blobs {
        tx.execute(
            "INSERT INTO sync_known_remote_blobs
               (provider, account_id, library_id, digest, byte_length, object_key, confirmed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(provider, account_id, library_id, digest) DO UPDATE SET
               byte_length = excluded.byte_length,
               object_key = excluded.object_key,
               confirmed_at = excluded.confirmed_at",
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                digest.as_prefixed_str(),
                *byte_length as i64,
                key.as_str(),
                now,
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn merge_remote_branch_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    branch: &VerifiedRemoteBranch,
    now: i64,
) -> DurablePublishResult<ReplicaState> {
    let mut local = load_replica_state_on(tx)?;
    local.merge_into(&branch.state)?;
    local.normalize()?;
    validate_merged_state_wire_invariants(&local)?;
    persist_replica_state_on(tx, &local, now)?;
    record_remote_blobs_in_tx(tx, dest, &branch.verified_blobs, now)?;
    tx.execute(
        "INSERT INTO sync_writer_manifest_receipts
           (provider, account_id, library_id, writer_id, generation, manifest_key,
            manifest_digest, receipt_kind, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'remote_merged', ?8)
         ON CONFLICT(provider, account_id, library_id, writer_id, generation) DO NOTHING",
        params![
            dest.provider,
            dest.account_id,
            dest.library_id.as_str(),
            branch.writer_id.to_string(),
            branch.generation as i64,
            branch.manifest_key.as_str(),
            branch.manifest_digest.as_prefixed_str(),
            now,
        ],
    )?;
    Ok(local)
}

// -----------------------------------------------------------------------------
// Relayed Fork Detection & Prior-Stage Reconciliation Helpers
// -----------------------------------------------------------------------------

fn max_writer_counter_in_register<T>(reg: &FieldRegister<T>, writer: WriterId) -> u64 {
    let mut max_c = 0u64;
    for cand in &reg.candidates {
        if cand.author.writer == writer {
            max_c = max_c.max(cand.author.counter);
        }
        max_c = max_c.max(cand.supersedes.get(&writer));
    }
    max_c
}

#[allow(clippy::too_many_arguments)]
fn check_register_relayed_fork<T: Clone + Eq>(
    domain: SyncDomain,
    entity_id: &str,
    secondary_id: &str,
    field: &str,
    current_writer: WriterId,
    remote_reg: &FieldRegister<T>,
    local_reg: Option<&FieldRegister<T>>,
    dirty_map: &BTreeMap<(SyncDomain, String, String, String), &DirtyRevision>,
) -> Option<String> {
    let key = (
        domain,
        entity_id.to_string(),
        secondary_id.to_string(),
        field.to_string(),
    );
    if let Some(dirty) = dirty_map.get(&key) {
        if dirty.writer_id == current_writer {
            let published_base = dirty.base_supersedes.get(&current_writer);
            let remote_max = max_writer_counter_in_register(remote_reg, current_writer);
            if remote_max > published_base {
                return Some(format!(
                    "relayed fork on {}/{entity_id}.{field}: remote references {}@{remote_max} above unpublished base {published_base}",
                    domain_as_str(domain),
                    current_writer
                ));
            }
            return None;
        }
    }

    // Even when this field is not locally dirty, detect any relayed candidate
    // authored by `current_writer` that is neither identical to nor superseded
    // by local state.
    for remote_cand in &remote_reg.candidates {
        if remote_cand.author.writer != current_writer {
            continue;
        }
        let known_locally = local_reg.is_some_and(|l| {
            l.candidates.iter().any(|lc| {
                lc == remote_cand
                    || lc.supersedes.get(&current_writer) >= remote_cand.author.counter
            })
        });
        if !known_locally {
            return Some(format!(
                "relayed fork on {}/{entity_id}.{field}: remote contains unknown candidate {}",
                domain_as_str(domain),
                remote_cand.author
            ));
        }
    }
    None
}

fn check_lifecycle_coverage_relayed_fork(
    domain: SyncDomain,
    entity_id: &str,
    current_writer: WriterId,
    remote_lifecycle: &FieldRegister<LifecycleState>,
    dirty_map: &BTreeMap<(SyncDomain, String, String, String), &DirtyRevision>,
) -> Option<String> {
    for cand in &remote_lifecycle.candidates {
        for (field_name, vv) in cand.value.carried_fields() {
            let remote_cov = vv.get(&current_writer);
            if remote_cov == 0 {
                continue;
            }
            let (target_domain, target_field) =
                if domain == SyncDomain::Books && field_name == "reading_state" {
                    (SyncDomain::ReadingStates, "position")
                } else {
                    (domain, field_name.as_str())
                };
            if let Some(dirty) = dirty_map.get(&(
                target_domain,
                entity_id.to_string(),
                String::new(),
                target_field.to_string(),
            )) {
                if dirty.writer_id == current_writer {
                    let published_base = dirty.base_supersedes.get(&current_writer);
                    if remote_cov > published_base {
                        return Some(format!(
                            "relayed lifecycle coverage fork on {}/{entity_id}.{field_name}: remote covers {}@{remote_cov} above base {published_base}",
                            domain_as_str(domain),
                            current_writer
                        ));
                    }
                }
            }
        }
    }
    None
}

/// Detect whether `remote_state` (including relayed history carried inside
/// another peer's full view) contains any edits, counters, lifecycle coverage,
/// or review increments authored by `current_writer` that conflict with our
/// local unpublished history or exceed what `current_writer` published locally.
pub(crate) fn detect_relayed_writer_fork(
    current_writer: WriterId,
    local_state: &ReplicaState,
    dirty_revisions: &[DirtyRevision],
    remote_state: &ReplicaState,
) -> Option<String> {
    let mut dirty_map: BTreeMap<(SyncDomain, String, String, String), &DirtyRevision> =
        BTreeMap::new();
    for rev in dirty_revisions {
        dirty_map.insert(
            (
                rev.domain,
                rev.entity_id.clone(),
                rev.secondary_id.clone(),
                rev.field.clone(),
            ),
            rev,
        );
    }

    for (id, r_book) in &remote_state.books {
        let l_book = local_state.books.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::Books,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_book.lifecycle,
            l_book.map(|b| &b.lifecycle),
            &dirty_map,
        )
        .or_else(|| {
            check_lifecycle_coverage_relayed_fork(
                SyncDomain::Books,
                id,
                current_writer,
                &r_book.lifecycle,
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Books,
                id,
                "",
                "title",
                current_writer,
                &r_book.title,
                l_book.map(|b| &b.title),
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Books,
                id,
                "",
                "author",
                current_writer,
                &r_book.author,
                l_book.map(|b| &b.author),
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Books,
                id,
                "",
                "description",
                current_writer,
                &r_book.description,
                l_book.map(|b| &b.description),
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Books,
                id,
                "",
                "genre",
                current_writer,
                &r_book.genre,
                l_book.map(|b| &b.genre),
                &dirty_map,
            )
        }) {
            return Some(reason);
        }
    }

    for (book_id, r_rs) in &remote_state.reading_states {
        let l_rs = local_state.reading_states.get(book_id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::ReadingStates,
            book_id,
            "",
            "position",
            current_writer,
            &r_rs.position,
            l_rs.map(|r| &r.position),
            &dirty_map,
        ) {
            return Some(reason);
        }
    }

    for (id, r_hl) in &remote_state.highlights {
        let l_hl = local_state.highlights.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::Highlights,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_hl.lifecycle,
            l_hl.map(|h| &h.lifecycle),
            &dirty_map,
        )
        .or_else(|| {
            check_lifecycle_coverage_relayed_fork(
                SyncDomain::Highlights,
                id,
                current_writer,
                &r_hl.lifecycle,
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Highlights,
                id,
                "",
                "color",
                current_writer,
                &r_hl.color,
                l_hl.map(|h| &h.color),
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Highlights,
                id,
                "",
                "note",
                current_writer,
                &r_hl.note,
                l_hl.map(|h| &h.note),
                &dirty_map,
            )
        }) {
            return Some(reason);
        }
    }

    for (id, r_bm) in &remote_state.bookmarks {
        let l_bm = local_state.bookmarks.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::Bookmarks,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_bm.lifecycle,
            l_bm.map(|b| &b.lifecycle),
            &dirty_map,
        )
        .or_else(|| {
            check_lifecycle_coverage_relayed_fork(
                SyncDomain::Bookmarks,
                id,
                current_writer,
                &r_bm.lifecycle,
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Bookmarks,
                id,
                "",
                "label",
                current_writer,
                &r_bm.label,
                l_bm.map(|b| &b.label),
                &dirty_map,
            )
        }) {
            return Some(reason);
        }
    }

    for (id, r_vw) in &remote_state.vocab_words {
        let l_vw = local_state.vocab_words.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::VocabWords,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_vw.lifecycle,
            l_vw.map(|v| &v.lifecycle),
            &dirty_map,
        )
        .or_else(|| {
            check_lifecycle_coverage_relayed_fork(
                SyncDomain::VocabWords,
                id,
                current_writer,
                &r_vw.lifecycle,
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::VocabWords,
                id,
                "",
                "schedule",
                current_writer,
                &r_vw.schedule,
                l_vw.map(|v| &v.schedule),
                &dirty_map,
            )
        }) {
            return Some(reason);
        }

        let remote_w_reviews = r_vw
            .reviews
            .writer_increments
            .get(&current_writer)
            .copied()
            .unwrap_or(0);
        if remote_w_reviews > 0 {
            let local_w_reviews = l_vw
                .and_then(|v| v.reviews.writer_increments.get(&current_writer).copied())
                .unwrap_or(0);
            let dirty_delta = dirty_map
                .get(&(
                    SyncDomain::VocabWords,
                    id.clone(),
                    String::new(),
                    "reviews".to_string(),
                ))
                .filter(|d| d.writer_id == current_writer)
                .map_or(0, |d| d.unpublished_review_delta);
            let local_published_w = local_w_reviews.saturating_sub(dirty_delta);
            if remote_w_reviews > local_published_w {
                return Some(format!(
                    "relayed vocab review fork on vocab_words/{id}: remote has {}={remote_w_reviews}, local published={local_published_w}",
                    current_writer
                ));
            }
        }
    }

    for (id, r_col) in &remote_state.collections {
        let l_col = local_state.collections.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::Collections,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_col.lifecycle,
            l_col.map(|c| &c.lifecycle),
            &dirty_map,
        )
        .or_else(|| {
            check_lifecycle_coverage_relayed_fork(
                SyncDomain::Collections,
                id,
                current_writer,
                &r_col.lifecycle,
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Collections,
                id,
                "",
                "name",
                current_writer,
                &r_col.name,
                l_col.map(|c| &c.name),
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Collections,
                id,
                "",
                "sort_order",
                current_writer,
                &r_col.sort_order,
                l_col.map(|c| &c.sort_order),
                &dirty_map,
            )
        }) {
            return Some(reason);
        }
    }

    for (cid, r_books) in &remote_state.collection_memberships {
        let l_books = local_state.collection_memberships.get(cid);
        for (bid, r_mem) in r_books {
            let l_mem = l_books.and_then(|m| m.get(bid));
            if let Some(reason) = check_register_relayed_fork(
                SyncDomain::CollectionMemberships,
                cid,
                bid,
                "state",
                current_writer,
                &r_mem.state,
                l_mem.map(|m| &m.state),
                &dirty_map,
            ) {
                return Some(reason);
            }
        }
    }

    for (id, r_chat) in &remote_state.chats {
        let l_chat = local_state.chats.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::Chats,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_chat.lifecycle,
            l_chat.map(|c| &c.lifecycle),
            &dirty_map,
        )
        .or_else(|| {
            check_lifecycle_coverage_relayed_fork(
                SyncDomain::Chats,
                id,
                current_writer,
                &r_chat.lifecycle,
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Chats,
                id,
                "",
                "title",
                current_writer,
                &r_chat.title,
                l_chat.map(|c| &c.title),
                &dirty_map,
            )
        })
        .or_else(|| {
            check_register_relayed_fork(
                SyncDomain::Chats,
                id,
                "",
                "pinned",
                current_writer,
                &r_chat.pinned,
                l_chat.map(|c| &c.pinned),
                &dirty_map,
            )
        }) {
            return Some(reason);
        }
    }

    for (id, r_msg) in &remote_state.chat_messages {
        let l_msg = local_state.chat_messages.get(id);
        if let Some(reason) = check_register_relayed_fork(
            SyncDomain::ChatMessages,
            id,
            "",
            "lifecycle",
            current_writer,
            &r_msg.lifecycle,
            l_msg.map(|m| &m.lifecycle),
            &dirty_map,
        ) {
            return Some(reason);
        }
    }

    None
}

fn observe_version_in_vv(vv: &mut VersionVector, writer: WriterId, counter: u64) {
    if counter == 0 {
        return;
    }
    if counter > vv.get(&writer) {
        let mut entries = vv.entries().clone();
        entries.insert(writer, counter);
        *vv = VersionVector::from_entries(entries);
        vv.normalize();
    }
}

fn drop_reissued_candidate<T: Clone + Eq>(
    reg: &mut FieldRegister<T>,
    reissued_author: AuthoringPair,
) {
    reg.candidates.retain(|c| c.author != reissued_author);
}

fn advance_candidate_supersedes<T: Clone + Eq>(
    reg: &mut FieldRegister<T>,
    target_author: AuthoringPair,
    confirmed_writer: WriterId,
    confirmed_counter: u64,
) {
    for cand in &mut reg.candidates {
        if cand.author == target_author {
            observe_version_in_vv(&mut cand.supersedes, confirmed_writer, confirmed_counter);
        }
    }
}

fn advance_lifecycle_coverage_for_confirmed(
    reg: &mut FieldRegister<LifecycleState>,
    target_author: AuthoringPair,
    confirmed_writer: WriterId,
    confirmed_fields: &BTreeMap<String, u64>,
) {
    for cand in &mut reg.candidates {
        if cand.author != target_author {
            continue;
        }
        if let LifecycleState::Deleted { covered_fields } = &mut cand.value {
            for (field_name, &counter) in confirmed_fields {
                if counter > 0 {
                    let vv = covered_fields.entry(field_name.clone()).or_default();
                    observe_version_in_vv(vv, confirmed_writer, counter);
                }
            }
            cand.value.normalize();
        }
    }
}

/// Apply a field-register adjustment (either removing a duplicate reissued
/// candidate or advancing a genuinely newer candidate's `supersedes` vector)
/// directly on `state`.
fn adjust_replica_field_for_prior_stage(
    state: &mut ReplicaState,
    domain: SyncDomain,
    entity_id: &str,
    secondary_id: &str,
    field: &str,
    remove_author: Option<AuthoringPair>,
    advance_supersedes: Option<(AuthoringPair, WriterId, u64)>,
) {
    macro_rules! apply_reg {
        ($reg:expr) => {{
            if let Some(rm) = remove_author {
                drop_reissued_candidate($reg, rm);
            }
            if let Some((target, cw, cc)) = advance_supersedes {
                advance_candidate_supersedes($reg, target, cw, cc);
            }
        }};
    }

    match domain {
        SyncDomain::Books => {
            if let Some(rec) = state.books.get_mut(entity_id) {
                match field {
                    "lifecycle" => apply_reg!(&mut rec.lifecycle),
                    "title" => apply_reg!(&mut rec.title),
                    "author" => apply_reg!(&mut rec.author),
                    "description" => apply_reg!(&mut rec.description),
                    "genre" => apply_reg!(&mut rec.genre),
                    _ => {}
                }
            }
        }
        SyncDomain::ReadingStates => {
            if let Some(rec) = state.reading_states.get_mut(entity_id) {
                if field == "position" {
                    apply_reg!(&mut rec.position);
                }
            }
        }
        SyncDomain::Highlights => {
            if let Some(rec) = state.highlights.get_mut(entity_id) {
                match field {
                    "lifecycle" => apply_reg!(&mut rec.lifecycle),
                    "color" => apply_reg!(&mut rec.color),
                    "note" => apply_reg!(&mut rec.note),
                    _ => {}
                }
            }
        }
        SyncDomain::Bookmarks => {
            if let Some(rec) = state.bookmarks.get_mut(entity_id) {
                match field {
                    "lifecycle" => apply_reg!(&mut rec.lifecycle),
                    "label" => apply_reg!(&mut rec.label),
                    _ => {}
                }
            }
        }
        SyncDomain::VocabWords => {
            if let Some(rec) = state.vocab_words.get_mut(entity_id) {
                match field {
                    "lifecycle" => apply_reg!(&mut rec.lifecycle),
                    "schedule" => apply_reg!(&mut rec.schedule),
                    _ => {}
                }
            }
        }
        SyncDomain::Collections => {
            if let Some(rec) = state.collections.get_mut(entity_id) {
                match field {
                    "lifecycle" => apply_reg!(&mut rec.lifecycle),
                    "name" => apply_reg!(&mut rec.name),
                    "sort_order" => apply_reg!(&mut rec.sort_order),
                    _ => {}
                }
            }
        }
        SyncDomain::CollectionMemberships => {
            if let Some(rec) = state
                .collection_memberships
                .get_mut(entity_id)
                .and_then(|m| m.get_mut(secondary_id))
            {
                if field == "state" {
                    apply_reg!(&mut rec.state);
                }
            }
        }
        SyncDomain::Chats => {
            if let Some(rec) = state.chats.get_mut(entity_id) {
                match field {
                    "lifecycle" => apply_reg!(&mut rec.lifecycle),
                    "title" => apply_reg!(&mut rec.title),
                    "pinned" => apply_reg!(&mut rec.pinned),
                    _ => {}
                }
            }
        }
        SyncDomain::ChatMessages => {
            if let Some(rec) = state.chat_messages.get_mut(entity_id) {
                if field == "lifecycle" {
                    apply_reg!(&mut rec.lifecycle);
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PriorStageReconcileOutcome {
    /// No staged row matched (already resolved concurrently).
    None,
    /// Prior writer's staged generation was confirmed remotely and credited once.
    CreditedConfirmed {
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
        manifest_digest: Sha256Digest,
        cleared_revisions: usize,
        retained_newer_revisions: usize,
    },
    /// Prior writer's staged generation definitively failed / was never staged
    /// remotely and was safely abandoned without reusing its generation number.
    Abandoned { writer_id: WriterId, generation: u64 },
}

fn advance_entity_lifecycle_coverage(
    state: &mut ReplicaState,
    domain: SyncDomain,
    entity_id: &str,
    target_author: AuthoringPair,
    confirmed_writer: WriterId,
    fields_cov: &BTreeMap<String, u64>,
) {
    match domain {
        SyncDomain::Books => {
            if let Some(b) = state.books.get_mut(entity_id) {
                advance_lifecycle_coverage_for_confirmed(
                    &mut b.lifecycle,
                    target_author,
                    confirmed_writer,
                    fields_cov,
                );
            }
        }
        SyncDomain::Highlights => {
            if let Some(h) = state.highlights.get_mut(entity_id) {
                advance_lifecycle_coverage_for_confirmed(
                    &mut h.lifecycle,
                    target_author,
                    confirmed_writer,
                    fields_cov,
                );
            }
        }
        SyncDomain::Bookmarks => {
            if let Some(b) = state.bookmarks.get_mut(entity_id) {
                advance_lifecycle_coverage_for_confirmed(
                    &mut b.lifecycle,
                    target_author,
                    confirmed_writer,
                    fields_cov,
                );
            }
        }
        SyncDomain::VocabWords => {
            if let Some(v) = state.vocab_words.get_mut(entity_id) {
                advance_lifecycle_coverage_for_confirmed(
                    &mut v.lifecycle,
                    target_author,
                    confirmed_writer,
                    fields_cov,
                );
            }
        }
        SyncDomain::Collections => {
            if let Some(c) = state.collections.get_mut(entity_id) {
                advance_lifecycle_coverage_for_confirmed(
                    &mut c.lifecycle,
                    target_author,
                    confirmed_writer,
                    fields_cov,
                );
            }
        }
        SyncDomain::Chats => {
            if let Some(c) = state.chats.get_mut(entity_id) {
                advance_lifecycle_coverage_for_confirmed(
                    &mut c.lifecycle,
                    target_author,
                    confirmed_writer,
                    fields_cov,
                );
            }
        }
        SyncDomain::ReadingStates
        | SyncDomain::CollectionMemberships
        | SyncDomain::ChatMessages => {}
    }
}

/// Return `true` iff our exact staged manifest (`manifest_key`, `manifest_length`,
/// `manifest_digest`) is currently `Staged` or `Confirmed` remotely on `provider`.
pub(crate) fn is_exact_staged_manifest_in_flight<P: SyncObjectProvider>(
    provider: &P,
    staged: &StagedGenerationSummary,
) -> DurablePublishResult<bool> {
    let expected_meta = ObjectMeta {
        byte_length: staged.manifest_length,
        digest: staged.manifest_digest.clone(),
    };
    Ok(match provider.confirmation_status(&staged.manifest_key)? {
        ConfirmationStatus::Confirmed { meta } | ConfirmationStatus::Staged { meta, .. } => {
            meta == expected_meta
        }
        ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. } => false,
    })
}

/// Load a writer's confirmed/merged generation ceiling together with all of its
/// recorded `'abandoned'` manifest receipts `(generation -> digest)` for `dest`.
pub(crate) fn load_writer_confirmed_ceiling_and_abandoned_on(
    conn: &Connection,
    dest: &DestinationKey,
    writer_id: WriterId,
) -> DurablePublishResult<(u64, BTreeMap<u64, Sha256Digest>)> {
    let writer_str = writer_id.to_string();
    let confirmed_col: i64 = conn
        .query_row(
            "SELECT last_confirmed_generation
             FROM sync_destination_writers
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                writer_str,
            ],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let mut max_confirmed = u64::try_from(confirmed_col)
        .map_err(|_| DurablePublishError::CorruptState("negative writer confirmed gen".into()))?;

    let max_receipt: i64 = conn.query_row(
        "SELECT COALESCE(MAX(generation), 0)
         FROM sync_writer_manifest_receipts
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4
           AND receipt_kind IN ('self_confirmed', 'remote_merged')",
        params![
            dest.provider,
            dest.account_id,
            dest.library_id.as_str(),
            writer_str,
        ],
        |r| r.get(0),
    )?;
    let max_receipt_u64 = u64::try_from(max_receipt)
        .map_err(|_| DurablePublishError::CorruptState("negative receipt max gen".into()))?;
    if max_receipt_u64 > max_confirmed {
        max_confirmed = max_receipt_u64;
    }

    let mut abandoned = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT generation, manifest_digest
         FROM sync_writer_manifest_receipts
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4
           AND receipt_kind = 'abandoned'",
    )?;
    let rows = stmt
        .query_map(
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                writer_str,
            ],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for (g_i64, d_raw) in rows {
        let g = u64::try_from(g_i64)
            .map_err(|_| DurablePublishError::CorruptState("negative abandoned gen".into()))?;
        let d = Sha256Digest::parse_canonical(&d_raw)?;
        abandoned.insert(g, d);
    }

    Ok((max_confirmed, abandoned))
}

/// Fail closed with `PriorStagePendingResolution` if `writer_id` has any
/// `'abandoned'` manifest receipt above `max_confirmed_gen` (never superseded
/// by a later confirmed generation of `writer_id`) whose exact manifest is
/// currently `Staged` or `Confirmed` remotely on `provider`.
pub(crate) fn ensure_no_live_unsuperseded_abandoned_manifest<P: SyncObjectProvider>(
    provider: &P,
    library_id: &LibraryId,
    writer_id: WriterId,
    max_confirmed_gen: u64,
    abandoned_receipts: &BTreeMap<u64, Sha256Digest>,
) -> DurablePublishResult<()> {
    for (&slot_gen, expected_digest) in abandoned_receipts {
        if slot_gen <= max_confirmed_gen {
            continue;
        }
        let slot_key = ObjectKey::manifest(library_id.clone(), writer_id, slot_gen)?;
        let exact_live_remote = match provider.confirmation_status(&slot_key)? {
            ConfirmationStatus::Confirmed { meta } | ConfirmationStatus::Staged { meta, .. } => {
                meta.digest == *expected_digest
            }
            ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. } => false,
        };
        if exact_live_remote {
            return Err(DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: slot_gen,
                object_key: slot_key.as_str(),
            });
        }
    }
    Ok(())
}

/// Reconcile a staged generation left behind by a prior writer after an
/// installation-token restore rotated `W1 -> W2` before local observation.
///
/// - If EVERY staged object of `(W1, gen)` is ALREADY confirmed remotely with
///   matching metadata, credits `(W1, gen)` exactly once (removing duplicate
///   reissued candidates/reviews from `W2`, retaining only genuinely newer
///   concurrent reviews/edits with updated causal bases, and advancing coverage
///   on any newer local deletions — even deletions dirtied AFTER `(W1, gen)`).
/// - If `(W1, gen)`'s manifest is still `Staged` or partially confirmed, OR if
///   `W1` has an earlier unsuperseded `'abandoned'` manifest still `Staged` or
///   `Confirmed` remotely, FAILS CLOSED with `PriorStagePendingResolution`
///   BEFORE dropping superseding staged evidence or mutating local state.
/// - Only when `(W1, gen)`'s manifest is definitively `Missing` or `Failed`
///   remotely (or already occupied by a divergent remote manifest) AND no
///   earlier unsuperseded abandoned manifest of `W1` is live remotely does it
///   abandon the prior stage (recording an `'abandoned'` receipt and deleting
///   only its owned pins).
fn reconcile_prior_writer_staged_generation<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    staged: &StagedGenerationSummary,
    abort_flag: Option<&AtomicBool>,
) -> DurablePublishResult<PriorStageReconcileOutcome> {
    check_not_aborted(abort_flag)?;
    let (manifest_bytes, objects, prior_max_confirmed, prior_abandoned) = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let manifest_bytes: Vec<u8> = tx.query_row(
            "SELECT manifest_bytes FROM sync_staged_generations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| r.get(0),
        )?;
        let objects = load_staged_objects_on(&tx, &token.destination)?;
        let _ = verify_staged_generation_integrity(
            &tx,
            &token.destination,
            runtime_mode,
            staged,
            &manifest_bytes,
            &objects,
        )?;
        let (max_confirmed, abandoned) = load_writer_confirmed_ceiling_and_abandoned_on(
            &tx,
            &token.destination,
            staged.writer_id,
        )?;
        tx.commit()?;
        (manifest_bytes, objects, max_confirmed, abandoned)
    };

    let mut all_confirmed = true;
    for obj in &objects {
        check_not_aborted(abort_flag)?;
        let expected_meta = ObjectMeta {
            byte_length: obj.byte_length,
            digest: obj.digest.clone(),
        };
        match provider.confirmation_status(&obj.object_key)? {
            ConfirmationStatus::Confirmed { meta } if meta == expected_meta => {}
            _ => {
                all_confirmed = false;
                break;
            }
        }
    }

    let now = chrono::Utc::now().timestamp_millis();

    if !all_confirmed {
        // Block BEFORE dropping superseding staged evidence (e.g. local-only G3)
        // if an earlier abandoned manifest of `staged.writer_id` (e.g. manifest-first
        // G2 whose blob failed) is still Staged or Confirmed remotely without a
        // higher confirmed generation superseding it.
        ensure_no_live_unsuperseded_abandoned_manifest(
            provider,
            &token.destination.library_id,
            staged.writer_id,
            prior_max_confirmed,
            &prior_abandoned,
        )?;

        // Only abandon when our staged manifest can NEVER confirm remotely
        // (either it was never staged / failed remotely, or a competing remote
        // manifest already occupied the key with divergent bytes). If our exact
        // manifest is still `Staged` or `Confirmed` remotely while dependencies
        // have not finished confirming, FAIL CLOSED and keep the stage pinned!
        if is_exact_staged_manifest_in_flight(provider, staged)? {
            return Err(DurablePublishError::PriorStagePendingResolution {
                writer_id: staged.writer_id,
                generation: staged.generation,
                object_key: staged.manifest_key.as_str(),
            });
        }

        check_not_aborted(abort_flag)?;
        let retired_pins = {
            let mut conn = db
                .conn
                .lock()
                .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            check_not_aborted(abort_flag)?;
            let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
            let Some(current) = load_staged_generation_summary_on(&tx, &token.destination)? else {
                return Ok(PriorStageReconcileOutcome::None);
            };
            if current.writer_id != staged.writer_id || current.generation != staged.generation {
                return Ok(PriorStageReconcileOutcome::None);
            }
            record_abandoned_receipt_in_tx(
                &tx,
                &token.destination,
                staged.writer_id,
                staged.generation,
                &staged.manifest_key,
                &staged.manifest_digest,
                now,
            )?;
            let retired = delete_staged_rows_in_tx(&tx, &token.destination)?;
            check_not_aborted(abort_flag)?;
            tx.commit()?;
            retired
        };
        remove_owned_pinned_files(&db.data_dir, &retired_pins);
        return Ok(PriorStageReconcileOutcome::Abandoned {
            writer_id: staged.writer_id,
            generation: staged.generation,
        });
    }

    // Prior writer's staged generation ALREADY confirmed remotely! Fetch its
    // manifest ONCE, verify exact length and digest against our locally pinned
    // `manifest_bytes` (preserving unavailable-object behavior when hidden),
    // and reconstruct strictly from those exact verified bytes so a stale body
    // can never credit the stage while dropping edits or reviews.
    check_not_aborted(abort_flag)?;
    let fetched_manifest = match provider.get(&staged.manifest_key) {
        Ok(b) => b,
        Err(ProviderError::NotFound { .. }) => {
            return Err(DurablePublishError::CompetingGenerationUnavailable {
                object_key: staged.manifest_key.as_str(),
                detail: "prior writer's confirmed staged generation is temporarily hidden"
                    .to_string(),
            });
        }
        Err(other) => return Err(DurablePublishError::Provider(other)),
    };
    let expected_manifest_meta = ObjectMeta::from_bytes(&manifest_bytes);
    let actual_manifest_meta = ObjectMeta::from_bytes(&fetched_manifest);
    if actual_manifest_meta.byte_length != expected_manifest_meta.byte_length {
        return Err(DurablePublishError::Format(
            FormatError::ByteLengthMismatch {
                object_key: staged.manifest_key.as_str(),
                expected: expected_manifest_meta.byte_length,
                actual: actual_manifest_meta.byte_length,
            },
        ));
    }
    if actual_manifest_meta.digest != expected_manifest_meta.digest {
        return Err(DurablePublishError::Format(FormatError::DigestMismatch {
            object_key: staged.manifest_key.as_str(),
            expected: expected_manifest_meta.digest.as_prefixed_str(),
            actual: actual_manifest_meta.digest.as_prefixed_str(),
        }));
    }
    let confirmed_gen = match reconstruct_generation_from_manifest_bytes(
        provider,
        &token.destination.library_id,
        Some(staged.writer_id),
        &staged.manifest_key,
        &fetched_manifest,
    ) {
        Ok(g) => g,
        Err(ReconstructError::Provider(ProviderError::NotFound { .. }))
        | Err(ReconstructError::Format(FormatError::MissingChunk { .. })) => {
            return Err(DurablePublishError::CompetingGenerationUnavailable {
                object_key: staged.manifest_key.as_str(),
                detail: "prior writer's confirmed staged generation is temporarily hidden"
                    .to_string(),
            });
        }
        Err(other) => return Err(DurablePublishError::Reconstruct(other)),
    };

    let confirmed_state_fp = compute_state_fingerprint(&confirmed_gen.state)?;

    check_not_aborted(abort_flag)?;
    let (cleared_revisions, retained_newer_revisions, retired_pins) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_not_aborted(abort_flag)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let Some(current) = load_staged_generation_summary_on(&tx, &token.destination)? else {
            return Ok(PriorStageReconcileOutcome::None);
        };
        if current.writer_id != staged.writer_id
            || current.generation != staged.generation
            || current.manifest_digest != staged.manifest_digest
        {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "prior staged generation changed during reconciliation".to_string(),
            });
        }

        // Record (W1, gen) as self-confirmed.
        tx.execute(
            "INSERT INTO sync_destination_writers
               (provider, account_id, library_id, writer_id,
                last_allocated_generation, last_confirmed_generation,
                last_confirmed_manifest_key, last_confirmed_manifest_digest,
                last_confirmed_manifest_bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(provider, account_id, library_id, writer_id) DO UPDATE SET
               last_allocated_generation = MAX(last_allocated_generation, excluded.last_allocated_generation),
               last_confirmed_generation = MAX(last_confirmed_generation, excluded.last_confirmed_generation),
               last_confirmed_manifest_key = excluded.last_confirmed_manifest_key,
               last_confirmed_manifest_digest = excluded.last_confirmed_manifest_digest,
               last_confirmed_manifest_bytes = excluded.last_confirmed_manifest_bytes,
               updated_at = excluded.updated_at",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                staged.writer_id.to_string(),
                staged.generation as i64,
                staged.manifest_key.as_str(),
                staged.manifest_digest.as_prefixed_str(),
                manifest_bytes.as_slice(),
                now,
            ],
        )?;
        tx.execute(
            "INSERT INTO sync_writer_manifest_receipts
               (provider, account_id, library_id, writer_id, generation, manifest_key,
                manifest_digest, receipt_kind, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'self_confirmed', ?8)
             ON CONFLICT(provider, account_id, library_id, writer_id, generation) DO UPDATE SET
               manifest_key = excluded.manifest_key,
               manifest_digest = excluded.manifest_digest,
               receipt_kind = 'self_confirmed',
               recorded_at = excluded.recorded_at",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                staged.writer_id.to_string(),
                staged.generation as i64,
                staged.manifest_key.as_str(),
                staged.manifest_digest.as_prefixed_str(),
                now,
            ],
        )?;
        let confirmed_blobs: Vec<(Sha256Digest, u64, ObjectKey)> = objects
            .iter()
            .filter(|o| o.object_kind == "blob")
            .map(|o| (o.digest.clone(), o.byte_length, o.object_key.clone()))
            .collect();
        record_remote_blobs_in_tx(&tx, &token.destination, &confirmed_blobs, now)?;

        let mut local_replica = load_replica_state_on(&tx)?;
        let staged_revs = load_staged_revisions_on(&tx, &token.destination)?;

        // Index EVERY confirmed non-lifecycle field counter & vocab review total
        // for `staged.writer_id` per `(domain, entity_id)` so ANY newer local
        // deletion (including deletions first dirtied AFTER `staged.generation`!)
        // covers those confirmed fields before `confirmed_gen.state` merges in.
        let mut confirmed_fields_by_entity: BTreeMap<(SyncDomain, String), BTreeMap<String, u64>> =
            BTreeMap::new();
        for sr in &staged_revs {
            if sr.field == "lifecycle" {
                continue;
            }
            if sr.domain == SyncDomain::VocabWords && sr.field == "reviews" {
                if let Some(vw) = confirmed_gen.state.vocab_words.get(&sr.entity_id) {
                    if let Some(&cnt) = vw.reviews.writer_increments.get(&sr.writer_id) {
                        confirmed_fields_by_entity
                            .entry((SyncDomain::VocabWords, sr.entity_id.clone()))
                            .or_default()
                            .insert("reviews".to_string(), cnt);
                    }
                }
                continue;
            }
            let (cov_domain, cov_field) = if sr.domain == SyncDomain::ReadingStates {
                (SyncDomain::Books, "reading_state".to_string())
            } else {
                (sr.domain, sr.field.clone())
            };
            confirmed_fields_by_entity
                .entry((cov_domain, sr.entity_id.clone()))
                .or_default()
                .insert(cov_field, sr.counter);
        }

        let mut cleared = 0usize;
        let mut retained = 0usize;

        for sr in &staged_revs {
            let domain_str = domain_as_str(sr.domain);
            let tracked_writer = sr.reissued_writer_id.unwrap_or(sr.writer_id);
            let tracked_counter = sr.reissued_counter.unwrap_or(sr.counter);
            let tracked_seq = sr.reissued_revision_seq.unwrap_or(sr.revision_seq);

            let current_dirty: Option<(String, i64, i64, String, i64)> = tx
                .query_row(
                    "SELECT writer_id, counter, revision_seq, base_supersedes_json,
                            unpublished_review_delta
                     FROM sync_dirty_revisions
                     WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                    params![domain_str, sr.entity_id, sr.secondary_id, sr.field],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;

            let Some((cur_w_raw, cur_c_i64, cur_seq_i64, cur_base_json, cur_delta_i64)) =
                current_dirty
            else {
                continue;
            };
            let cur_writer = WriterId::parse(&cur_w_raw)
                .map_err(|e| DurablePublishError::CorruptState(format!("dirty writer: {e}")))?;
            if cur_writer != tracked_writer {
                retained += 1;
                continue;
            }
            let cur_counter = u64::try_from(cur_c_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative dirty counter".into()))?;
            let cur_seq = u64::try_from(cur_seq_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative dirty seq".into()))?;
            let cur_delta = u64::try_from(cur_delta_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative dirty delta".into()))?;

            if sr.domain == SyncDomain::VocabWords && sr.field == "reviews" {
                let remaining = cur_delta.checked_sub(sr.included_review_delta).ok_or_else(|| {
                    DurablePublishError::CorruptState(format!(
                        "prior-stage vocab review underflow for {}: current={cur_delta}, included={}",
                        sr.entity_id, sr.included_review_delta
                    ))
                })?;
                if let Some(vw) = local_replica.vocab_words.get_mut(&sr.entity_id) {
                    let existing_w = vw
                        .reviews
                        .writer_increments
                        .get(&cur_writer)
                        .copied()
                        .unwrap_or(0);
                    let updated_w = existing_w.checked_sub(sr.included_review_delta).ok_or_else(
                        || {
                            DurablePublishError::CorruptState(format!(
                                "prior-stage vocab increment underflow on {cur_writer} for {}",
                                sr.entity_id
                            ))
                        },
                    )?;
                    if updated_w == 0 {
                        vw.reviews.writer_increments.remove(&cur_writer);
                    } else {
                        vw.reviews.writer_increments.insert(cur_writer, updated_w);
                    }
                }
                if remaining == 0 {
                    tx.execute(
                        "DELETE FROM sync_dirty_revisions
                         WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                        params![domain_str, sr.entity_id, sr.secondary_id, sr.field],
                    )?;
                    cleared += 1;
                } else {
                    tx.execute(
                        "UPDATE sync_dirty_revisions
                         SET unpublished_review_delta = ?1, updated_at = ?2
                         WHERE domain = ?3 AND entity_id = ?4 AND secondary_id = ?5 AND field = ?6",
                        params![
                            remaining as i64,
                            now,
                            domain_str,
                            sr.entity_id,
                            sr.secondary_id,
                            sr.field,
                        ],
                    )?;
                    retained += 1;
                }
                continue;
            }

            let has_newer_edit = sr.had_newer_edit_at_rotation
                || cur_counter != tracked_counter
                || cur_seq != tracked_seq;

            if !has_newer_edit {
                if let Ok(rm_author) = AuthoringPair::new(tracked_writer, tracked_counter) {
                    adjust_replica_field_for_prior_stage(
                        &mut local_replica,
                        sr.domain,
                        &sr.entity_id,
                        &sr.secondary_id,
                        &sr.field,
                        Some(rm_author),
                        None,
                    );
                }
                tx.execute(
                    "DELETE FROM sync_dirty_revisions
                     WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                    params![domain_str, sr.entity_id, sr.secondary_id, sr.field],
                )?;
                cleared += 1;
            } else {
                if sr.counter > 0 {
                    if let Ok(cur_author) = AuthoringPair::new(cur_writer, cur_counter) {
                        adjust_replica_field_for_prior_stage(
                            &mut local_replica,
                            sr.domain,
                            &sr.entity_id,
                            &sr.secondary_id,
                            &sr.field,
                            None,
                            Some((cur_author, sr.writer_id, sr.counter)),
                        );
                    }

                    let mut base: VersionVector = serde_json::from_str(&cur_base_json)
                        .map_err(|e| DurablePublishError::CorruptState(format!("base_vv: {e}")))?;
                    if sr.counter > base.get(&sr.writer_id) {
                        observe_version_in_vv(&mut base, sr.writer_id, sr.counter);
                        let updated_json = serde_json::to_string(&base).map_err(|e| {
                            DurablePublishError::CorruptState(format!("encode base_vv: {e}"))
                        })?;
                        tx.execute(
                            "UPDATE sync_dirty_revisions
                             SET base_supersedes_json = ?1, updated_at = ?2
                             WHERE domain = ?3 AND entity_id = ?4 AND secondary_id = ?5 AND field = ?6",
                            params![
                                updated_json,
                                now,
                                domain_str,
                                sr.entity_id,
                                sr.secondary_id,
                                sr.field,
                            ],
                        )?;
                    }
                }
                retained += 1;
            }
        }

        // Follow ANY newer local lifecycle deletion for every entity whose
        // fields/reviews were confirmed in `(staged.writer_id, staged.generation)`
        // — including deletions that were first dirtied AFTER the stage!
        for ((entity_domain, entity_id), fields_cov) in &confirmed_fields_by_entity {
            let lifecycle_dirty: Option<(String, i64)> = tx
                .query_row(
                    "SELECT writer_id, counter FROM sync_dirty_revisions
                     WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = '' AND field = 'lifecycle'",
                    params![domain_as_str(*entity_domain), entity_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((lw_raw, lc_i64)) = lifecycle_dirty {
                if let (Ok(lw), Ok(lc)) = (WriterId::parse(&lw_raw), u64::try_from(lc_i64)) {
                    if let Ok(lifecycle_author) = AuthoringPair::new(lw, lc) {
                        advance_entity_lifecycle_coverage(
                            &mut local_replica,
                            *entity_domain,
                            entity_id,
                            lifecycle_author,
                            staged.writer_id,
                            fields_cov,
                        );
                    }
                }
            }
        }

        local_replica.merge_into(&confirmed_gen.state)?;
        local_replica.normalize()?;
        validate_merged_state_wire_invariants(&local_replica)?;
        persist_replica_state_on(&tx, &local_replica, now)?;

        tx.execute(
            "UPDATE sync_destinations
             SET last_synced_state_digest = ?1, updated_at = ?2
             WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
            params![
                confirmed_state_fp.as_prefixed_str(),
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
        )?;

        let retired = delete_staged_rows_in_tx(&tx, &token.destination)?;
        check_not_aborted(abort_flag)?;
        tx.commit()?;
        (cleared, retained, retired)
    };

    remove_owned_pinned_files(&db.data_dir, &retired_pins);
    Ok(PriorStageReconcileOutcome::CreditedConfirmed {
        writer_id: staged.writer_id,
        generation: staged.generation,
        manifest_key: staged.manifest_key.clone(),
        manifest_digest: staged.manifest_digest.clone(),
        cleared_revisions,
        retained_newer_revisions,
    })
}

/// Consolidated atomic writer rotation helper shared by direct fork recovery
/// and relayed-peer fork recovery: checks outside the write lock that the
/// outgoing writer has no live unsuperseded `'abandoned'` manifest remotely,
/// verifies active binding, records any active stage as `'abandoned'`, merges
/// verified remote branches, optionally clears `last_synced_state_digest`
/// (when rescuing shadowed history), and deletes only owned retired pins after
/// commit.
fn rotate_abandon_and_merge_branches<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    expected_old_writer: WriterId,
    branches: &[VerifiedRemoteBranch],
    clear_synced_fingerprint: bool,
) -> DurablePublishResult<LocalSyncState> {
    let (max_confirmed, abandoned) = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let info = load_writer_confirmed_ceiling_and_abandoned_on(
            &tx,
            &token.destination,
            expected_old_writer,
        )?;
        tx.commit()?;
        info
    };
    ensure_no_live_unsuperseded_abandoned_manifest(
        provider,
        &token.destination.library_id,
        expected_old_writer,
        max_confirmed,
        &abandoned,
    )?;

    let (rotated_state, retired_pins) = rotate_writer_identity_with(
        db,
        Some(expected_old_writer),
        |tx, _rotated, _prev, now| {
            verify_active_binding_on(tx, token, runtime_mode)
                .map_err(|e| AppError::Other(e.to_string()))?;
            if let Some(existing_staged) =
                load_staged_generation_summary_on(tx, &token.destination)
                    .map_err(|e| AppError::Other(e.to_string()))?
            {
                record_abandoned_receipt_in_tx(
                    tx,
                    &token.destination,
                    existing_staged.writer_id,
                    existing_staged.generation,
                    &existing_staged.manifest_key,
                    &existing_staged.manifest_digest,
                    now,
                )
                .map_err(|e| AppError::Other(e.to_string()))?;
            }
            let retired = delete_staged_rows_in_tx(tx, &token.destination)
                .map_err(|e| AppError::Other(e.to_string()))?;
            for branch in branches {
                merge_remote_branch_in_tx(tx, &token.destination, branch, now)
                    .map_err(|e| AppError::Other(e.to_string()))?;
            }
            if clear_synced_fingerprint {
                tx.execute(
                    "UPDATE sync_destinations
                     SET last_synced_state_digest = NULL, updated_at = ?1
                     WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4",
                    params![
                        now,
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                )?;
            }
            Ok(retired)
        },
    )?;
    remove_owned_pinned_files(&db.data_dir, &retired_pins);
    Ok(rotated_state)
}

// -----------------------------------------------------------------------------
// Phase 1: Remote Compatibility & Fork Detection / Recovery
// -----------------------------------------------------------------------------

pub(crate) fn pause_destination_unsupported(
    db: &Db,
    token: &BindingToken,
    reason: &str,
) -> DurablePublishResult<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(active) = load_active_destination_on(&tx)? {
        if active.destination == token.destination && active.binding_epoch == token.binding_epoch {
            let next_epoch = active.binding_epoch.saturating_add(1);
            tx.execute(
                "UPDATE sync_destinations
                 SET binding_epoch = ?1, status = 'paused_unsupported', is_active = 0,
                     pause_reason = ?2, updated_at = ?3
                 WHERE provider = ?4 AND account_id = ?5 AND library_id = ?6",
                params![
                    next_epoch as i64,
                    reason,
                    now,
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                ],
            )?;
            tx.commit()?;
        }
    }
    Ok(())
}

fn collect_verified_blobs_for_manifest<P: SyncObjectProvider>(
    provider: &P,
    manifest: &LibraryManifest,
) -> DurablePublishResult<Vec<(Sha256Digest, u64, ObjectKey)>> {
    let mut verified_blobs = Vec::new();
    for blob_ref in &manifest.blobs {
        if is_blob_remotely_confirmed(provider, blob_ref)? {
            verified_blobs.push((
                blob_ref.digest.clone(),
                blob_ref.byte_length,
                blob_ref.object_key.clone(),
            ));
        }
    }
    Ok(verified_blobs)
}

#[allow(clippy::too_many_arguments)]
fn verify_and_reconstruct_specific_branch<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    expected_protection_mode: ProtectionMode,
    provider: &P,
    library_id: &LibraryId,
    writer_id: WriterId,
    manifest_key: &ObjectKey,
    expected_meta: Option<&ObjectMeta>,
    cached_bytes: Option<&[u8]>,
) -> DurablePublishResult<VerifiedRemoteBranch> {
    let manifest_bytes = if let Some(bytes) = cached_bytes {
        bytes.to_vec()
    } else {
        match provider.get(manifest_key) {
            Ok(b) => b,
            Err(ProviderError::NotFound { .. }) => {
                return Err(DurablePublishError::CompetingGenerationUnavailable {
                    object_key: manifest_key.as_str(),
                    detail: "competing manifest is not readable".to_string(),
                });
            }
            Err(other) => return Err(DurablePublishError::Provider(other)),
        }
    };
    let actual_meta = ObjectMeta::from_bytes(&manifest_bytes);
    if let Some(meta) = expected_meta {
        if actual_meta.byte_length != meta.byte_length {
            return Err(DurablePublishError::Format(
                FormatError::ByteLengthMismatch {
                    object_key: manifest_key.as_str(),
                    expected: meta.byte_length,
                    actual: actual_meta.byte_length,
                },
            ));
        }
        if actual_meta.digest != meta.digest {
            return Err(DurablePublishError::Format(FormatError::DigestMismatch {
                object_key: manifest_key.as_str(),
                expected: meta.digest.as_prefixed_str(),
                actual: actual_meta.digest.as_prefixed_str(),
            }));
        }
    }
    // Validate format_version and protection_mode against BOTH runtime_mode AND
    // the destination's bound protection_mode BEFORE fetching chunks or merging!
    let header_manifest = match decode_manifest(
        library_id,
        Some(writer_id),
        manifest_key,
        &manifest_bytes,
    ) {
        Ok(m) => m,
        Err(
            err @ (FormatError::UnsupportedFormatVersion { .. }
            | FormatError::UnsupportedProtectionMode { .. }
            | FormatError::ProtectionModeMismatch { .. }),
        ) => {
            let detail = err.to_string();
            pause_destination_unsupported(db, token, &detail)?;
            return Err(DurablePublishError::RemoteFormatUnsupported {
                object_key: manifest_key.as_str(),
                detail,
            });
        }
        Err(other) => return Err(DurablePublishError::Format(other)),
    };
    if let Err(err) =
        validate_protection_mode_for_runtime(header_manifest.protection_mode, runtime_mode)
    {
        let detail = err.to_string();
        pause_destination_unsupported(db, token, &detail)?;
        return Err(DurablePublishError::RemoteFormatUnsupported {
            object_key: manifest_key.as_str(),
            detail,
        });
    }
    if header_manifest.protection_mode != expected_protection_mode {
        let detail = FormatError::ProtectionModeMismatch {
            object_key: manifest_key.as_str(),
            expected: expected_protection_mode,
            actual: header_manifest.protection_mode,
        }
        .to_string();
        pause_destination_unsupported(db, token, &detail)?;
        return Err(DurablePublishError::RemoteFormatUnsupported {
            object_key: manifest_key.as_str(),
            detail,
        });
    }
    let reconstructed = match reconstruct_generation_from_manifest_bytes(
        provider,
        library_id,
        Some(writer_id),
        manifest_key,
        &manifest_bytes,
    ) {
        Ok(r) => r,
        Err(ReconstructError::Provider(ProviderError::NotFound { .. }))
        | Err(ReconstructError::Format(FormatError::MissingChunk { .. })) => {
            return Err(DurablePublishError::CompetingGenerationUnavailable {
                object_key: manifest_key.as_str(),
                detail: "one or more chunks of competing generation are unavailable".to_string(),
            });
        }
        Err(ReconstructError::Format(
            err @ (FormatError::UnsupportedFormatVersion { .. }
            | FormatError::UnsupportedProtectionMode { .. }
            | FormatError::ProtectionModeMismatch { .. }),
        )) => {
            let detail = err.to_string();
            pause_destination_unsupported(db, token, &detail)?;
            return Err(DurablePublishError::RemoteFormatUnsupported {
                object_key: manifest_key.as_str(),
                detail,
            });
        }
        Err(other) => return Err(DurablePublishError::Reconstruct(other)),
    };
    let verified_blobs = collect_verified_blobs_for_manifest(provider, &reconstructed.manifest)?;
    Ok(VerifiedRemoteBranch {
        writer_id,
        generation: reconstructed.manifest.generation,
        manifest_key: manifest_key.clone(),
        manifest_digest: actual_meta.digest,
        manifest_bytes,
        state: reconstructed.state,
        verified_blobs,
    })
}

#[allow(clippy::too_many_arguments)]
fn verify_and_reconstruct_remote_branch<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    expected_protection_mode: ProtectionMode,
    provider: &P,
    library_id: &LibraryId,
    writer_id: WriterId,
    cached_manifests: &BTreeMap<ObjectKey, Vec<u8>>,
) -> DurablePublishResult<Option<VerifiedRemoteBranch>> {
    let (scan, selected_raw) = match reconstruct_latest_complete_generation_with_bytes(
        provider,
        library_id,
        writer_id,
        cached_manifests,
        Some(expected_protection_mode),
    ) {
        Ok(res) => res,
        Err(ReconstructError::Format(
            err @ (FormatError::UnsupportedFormatVersion { .. }
            | FormatError::UnsupportedProtectionMode { .. }
            | FormatError::ProtectionModeMismatch { .. }),
        )) => {
            let detail = err.to_string();
            pause_destination_unsupported(db, token, &detail)?;
            return Err(DurablePublishError::RemoteFormatUnsupported {
                object_key: ObjectKey::writer_manifests_prefix(library_id, writer_id),
                detail,
            });
        }
        Err(other) => return Err(DurablePublishError::Reconstruct(other)),
    };
    let (Some(reconstructed), Some((manifest_key, manifest_bytes, manifest_digest))) =
        (scan.selected, selected_raw)
    else {
        return Ok(None);
    };
    if let Err(err) =
        validate_protection_mode_for_runtime(reconstructed.manifest.protection_mode, runtime_mode)
    {
        let detail = err.to_string();
        pause_destination_unsupported(db, token, &detail)?;
        return Err(DurablePublishError::RemoteFormatUnsupported {
            object_key: manifest_key.as_str(),
            detail,
        });
    }
    if reconstructed.manifest.protection_mode != expected_protection_mode {
        let detail = FormatError::ProtectionModeMismatch {
            object_key: manifest_key.as_str(),
            expected: expected_protection_mode,
            actual: reconstructed.manifest.protection_mode,
        }
        .to_string();
        pause_destination_unsupported(db, token, &detail)?;
        return Err(DurablePublishError::RemoteFormatUnsupported {
            object_key: manifest_key.as_str(),
            detail,
        });
    }
    let verified_blobs = collect_verified_blobs_for_manifest(provider, &reconstructed.manifest)?;

    Ok(Some(VerifiedRemoteBranch {
        writer_id,
        generation: reconstructed.manifest.generation,
        manifest_key,
        manifest_digest,
        manifest_bytes,
        state: reconstructed.state,
        verified_blobs,
    }))
}

/// Inspect remote manifests before comparing counters, merging, or publishing:
/// 1. Validates runtime protection guard, active binding, and local identity.
///    If a prior writer left behind a staged generation across an
///    install-token rotation, reconciles it FIRST (crediting already-confirmed
///    reviews/edits exactly once before abandoning unconfirmed work).
/// 2. Checks EVERY visible remote manifest across all writers for
///    `format_version` and `protection_mode`; unsupported remote formats pause
///    the destination fail-closed without downgrading or overwriting.
/// 3. Checks BOTH visible manifests AND skipped/abandoned/unconfirmed
///    allocation slots (via `confirmation_status`) for our current writer. Any
///    unexplained remote generation, occupied skipped slot, or divergent digest
///    reconstructs EVERY actual conflicting generation directly (failing closed
///    if any divergent history is unavailable!), rotates the writer BEFORE
///    counter comparison or publishing, merges the conflicting branches, and
///    ensures shadowed edits are republished under the rotated writer.
/// 4. Reconciles any newer verified complete remote generation authored by a
///    prior writer of this destination (e.g. after a Time Machine restore).
pub fn check_remote_compatibility_and_forks<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
) -> DurablePublishResult<RemoteCheckOutcome> {
    let planned =
        plan_remote_compatibility_and_forks(db, token, runtime_mode, provider, false, None)?;

    let mut active_writer = planned.active_writer;
    let mut rotated_from = None;
    let mut fork_reason = None;
    let mut merged_remote_generations = Vec::new();

    if let Some(df) = planned.direct_fork {
        let mut all_branches = df.branches;
        all_branches.extend(planned.prior_writer_branches);
        let merged_pairs: Vec<(WriterId, u64)> = all_branches
            .iter()
            .map(|b| (b.writer_id, b.generation))
            .collect();
        let rotated_state = rotate_abandon_and_merge_branches(
            db,
            token,
            runtime_mode,
            provider,
            df.old_writer,
            &all_branches,
            df.rescued_shadowed_conflict,
        )?;
        rotated_from = Some(df.old_writer);
        active_writer = rotated_state.writer_id;
        fork_reason = Some(df.reason.clone());
        merged_remote_generations.extend(merged_pairs);
        log::info!(
            "sync::publish: recovered from writer fork ({}): rotated {} -> {}",
            df.reason,
            df.old_writer,
            active_writer
        );
    } else if !planned.prior_writer_branches.is_empty() {
        // Check EVERY individual prior-writer branch for relayed history
        // authored by our current writer BEFORE merging!
        let (local_before, dirty_before) = {
            let mut conn = db.reader();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
            let replica = load_replica_state_on(&tx)?;
            let dirty = list_dirty_revisions_on(&tx)?;
            tx.commit()?;
            (replica, dirty)
        };
        let relayed_reason = planned.prior_writer_branches.iter().find_map(|branch| {
            detect_relayed_writer_fork(active_writer, &local_before, &dirty_before, &branch.state)
        });
        if let Some(reason) = relayed_reason {
            let old_writer = active_writer;
            let merged_pairs: Vec<(WriterId, u64)> = planned
                .prior_writer_branches
                .iter()
                .map(|b| (b.writer_id, b.generation))
                .collect();
            let rotated_state = rotate_abandon_and_merge_branches(
                db,
                token,
                runtime_mode,
                provider,
                old_writer,
                &planned.prior_writer_branches,
                true,
            )?;
            rotated_from = Some(old_writer);
            active_writer = rotated_state.writer_id;
            fork_reason = Some(reason.clone());
            merged_remote_generations.extend(merged_pairs);
            log::info!(
                "sync::publish: rotated {} -> {} on relayed fork in prior-writer branch ({reason})",
                old_writer,
                active_writer
            );
        } else {
            let branch_fps: Vec<Sha256Digest> = planned
                .prior_writer_branches
                .iter()
                .map(|b| compute_state_fingerprint(&b.state))
                .collect::<DurablePublishResult<Vec<_>>>()?;
            let now = chrono::Utc::now().timestamp_millis();
            let mut conn = db
                .conn
                .lock()
                .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
            let cur_local = load_replica_state_on(&tx)?;
            let cur_dirty = list_dirty_revisions_on(&tx)?;
            for branch in &planned.prior_writer_branches {
                if let Some(reason) =
                    detect_relayed_writer_fork(active_writer, &cur_local, &cur_dirty, &branch.state)
                {
                    return Err(DurablePublishError::ConcurrentStateChange {
                        detail: format!(
                            "relayed fork emerged concurrently in prior-writer branch: {reason}"
                        ),
                    });
                }
            }
            for (branch, branch_fp) in planned.prior_writer_branches.iter().zip(branch_fps.iter()) {
                let merged_local = merge_remote_branch_in_tx(&tx, &token.destination, branch, now)?;
                if list_dirty_revisions_on(&tx)?.is_empty() && merged_local == branch.state {
                    tx.execute(
                        "UPDATE sync_destinations
                         SET last_synced_state_digest = ?1, updated_at = ?2
                         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
                        params![
                            branch_fp.as_prefixed_str(),
                            now,
                            token.destination.provider,
                            token.destination.account_id,
                            token.destination.library_id.as_str(),
                        ],
                    )?;
                }
                merged_remote_generations.push((branch.writer_id, branch.generation));
            }
            tx.commit()?;
        }
    }

    Ok(RemoteCheckOutcome {
        active_writer,
        rotated_from,
        fork_reason,
        merged_remote_generations,
        abandoned_stale_staged_generation: planned.abandoned_stale_staged_generation,
    })
}

/// Read-only remote compatibility, direct-fork, and prior-writer planning pass.
///
/// Never commits remote branch merges or writer rotations into SQLite so M3c
/// can check every individual branch for relayed forks and commit branch
/// merges, visible projection, receipts, and download queue updates inside ONE
/// atomic `BEGIN IMMEDIATE` transaction (or roll back all of them on error).
///
/// When `allow_transient_peer_errors` is true, transient read errors on
/// unrelated peer writers' manifests are isolated into
/// `transient_peer_manifests` so healthy writers can still receive while local
/// publication remains fail-closed.
pub(crate) fn plan_remote_compatibility_and_forks<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    allow_transient_peer_errors: bool,
    abort_flag: Option<&AtomicBool>,
) -> DurablePublishResult<PlannedRemoteCheck> {
    check_not_aborted(abort_flag)?;
    let mut local_state = ensure_or_rotate_identity(db)?;
    {
        let conn = db.reader();
        let _ = verify_active_binding_on(&conn, token, runtime_mode)?;
        if local_state.capture_state != CaptureState::Active {
            return Err(DurablePublishError::CaptureNotReady {
                state: local_state.capture_state,
            });
        }
    }

    // Reconcile any staged generation left behind by a prior writer across a
    // restore/rotation BEFORE checking forks or abandoning it.
    let mut abandoned_stale_staged_generation = None;
    let prior_staged_opt = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let current_local = load_local_state_opt_on(&tx)?
            .ok_or_else(|| DurablePublishError::CorruptState("sync_local_state missing".into()))?;
        local_state = current_local;
        let staged = load_staged_generation_summary_on(&tx, &token.destination)?;
        tx.commit()?;
        staged.filter(|s| s.writer_id != local_state.writer_id)
    };
    if let Some(prior_staged) = prior_staged_opt {
        if let PriorStageReconcileOutcome::Abandoned {
            writer_id,
            generation,
        } = reconcile_prior_writer_staged_generation(
            db,
            token,
            runtime_mode,
            provider,
            &prior_staged,
            abort_flag,
        )? {
            abandoned_stale_staged_generation = Some((writer_id, generation));
        }
    }

    let writers_prefix = format!(
        "v2/libraries/{}/writers/",
        token.destination.library_id.as_str()
    );
    let raw_listed = provider.list_prefix(&writers_prefix)?;

    // Deduplicate listing entries deterministically and fail closed on
    // cross-library objects or conflicting metadata for the same key.
    let mut dedup_listed: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
    for entry in raw_listed {
        if entry.key.library_id() != &token.destination.library_id {
            return Err(DurablePublishError::Format(
                FormatError::CrossLibraryObject {
                    expected: token.destination.library_id.as_str().to_string(),
                    actual: entry.key.library_id().as_str().to_string(),
                    object_key: entry.key.as_str(),
                },
            ));
        }
        if let Some(prev) = dedup_listed.get(&entry.key) {
            if prev.byte_length != entry.meta.byte_length {
                return Err(DurablePublishError::Format(
                    FormatError::ByteLengthMismatch {
                        object_key: entry.key.as_str(),
                        expected: prev.byte_length,
                        actual: entry.meta.byte_length,
                    },
                ));
            }
            if prev.digest != entry.meta.digest {
                return Err(DurablePublishError::Format(FormatError::DigestMismatch {
                    object_key: entry.key.as_str(),
                    expected: prev.digest.as_prefixed_str(),
                    actual: entry.meta.digest.as_prefixed_str(),
                }));
            }
        } else {
            dedup_listed.insert(entry.key, entry.meta);
        }
    }

    // Load our receipts, allocated ceiling, staged generation, verified
    // receipts, and prior writers in ONE read snapshot before fetching manifests
    // so we know which writers are local/prior vs unrelated peers.
    struct WriterCheckSnapshot {
        expected_protection_mode: ProtectionMode,
        self_receipts: BTreeMap<u64, Sha256Digest>,
        abandoned_receipts: BTreeMap<u64, Sha256Digest>,
        last_allocated_generation: u64,
        staged_summary: Option<StagedGenerationSummary>,
        prior_writers: BTreeMap<WriterId, (u64, BTreeMap<u64, Sha256Digest>)>,
        verified_receipts: BTreeMap<ObjectKey, Sha256Digest>,
    }

    let snap = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let active_dest = verify_active_binding_on(&tx, token, runtime_mode)?;
        let expected_protection_mode = ProtectionMode::parse(&active_dest.protection_mode)
            .map_err(|e| DurablePublishError::CorruptState(format!("destination mode: {e}")))?;

        let mut verified_receipts: BTreeMap<ObjectKey, Sha256Digest> = BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT manifest_key, manifest_digest
                 FROM sync_writer_manifest_receipts
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND receipt_kind IN ('self_confirmed', 'remote_merged')",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            for (k_raw, d_raw) in rows {
                if let (Ok(k), Ok(d)) =
                    (ObjectKey::parse(&k_raw), Sha256Digest::parse_canonical(&d_raw))
                {
                    verified_receipts.insert(k, d);
                }
            }
            // Also recognize already-verified rescued/received manifests from
            // `sync_writer_receive_state` for non-local writers (e.g. a
            // same-number divergent fork rescued before rotation) so idle
            // passes skip re-fetching them while local-writer self-receipts
            // still detect forks on the active writer.
            let has_receive_state_table: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_writer_receive_state')",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if has_receive_state_table {
                let mut stmt = tx.prepare(
                    "SELECT writer_id, last_applied_manifest_key, last_applied_manifest_digest
                     FROM sync_writer_receive_state
                     WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                       AND last_applied_manifest_key IS NOT NULL
                       AND last_applied_manifest_digest IS NOT NULL",
                )?;
                let recv_rows = stmt
                    .query_map(
                        params![
                            token.destination.provider,
                            token.destination.account_id,
                            token.destination.library_id.as_str(),
                        ],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        },
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                for (w_raw, k_raw, d_raw) in recv_rows {
                    if let (Ok(w), Ok(k), Ok(d)) = (
                        WriterId::parse(&w_raw),
                        ObjectKey::parse(&k_raw),
                        Sha256Digest::parse_canonical(&d_raw),
                    ) {
                        if w != local_state.writer_id {
                            verified_receipts.insert(k, d);
                        }
                    }
                }
            }
            let staged_row: Option<(String, String, String, Vec<u8>)> = tx
                .query_row(
                    "SELECT writer_id, manifest_key, manifest_digest, manifest_bytes
                     FROM sync_staged_generations
                     WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            if let Some((w_raw, k_raw, d_raw, m_bytes)) = staged_row {
                if let (Ok(w), Ok(k), Ok(d)) = (
                    WriterId::parse(&w_raw),
                    ObjectKey::parse(&k_raw),
                    Sha256Digest::parse_canonical(&d_raw),
                ) {
                    if Sha256Digest::from_bytes(&m_bytes) == d
                        && decode_manifest(&token.destination.library_id, Some(w), &k, &m_bytes)
                            .and_then(|m| {
                                validate_protection_mode_for_runtime(
                                    m.protection_mode,
                                    runtime_mode,
                                )
                                .map_err(|_| FormatError::UnsupportedProtectionMode {
                                    mode: m.protection_mode.as_str().to_string(),
                                })
                            })
                            .is_ok()
                    {
                        verified_receipts.insert(k, d);
                    }
                }
            }
        }

        let mut self_receipts: BTreeMap<u64, Sha256Digest> = BTreeMap::new();
        let mut abandoned_receipts: BTreeMap<u64, Sha256Digest> = BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT generation, manifest_digest, receipt_kind
                 FROM sync_writer_manifest_receipts
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND writer_id = ?4 AND receipt_kind IN ('self_confirmed', 'abandoned')",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                        local_state.writer_id.to_string(),
                    ],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            for (g, d_raw, kind) in rows {
                let gen_u64 = u64::try_from(g)
                    .map_err(|_| DurablePublishError::CorruptState("negative receipt gen".into()))?;
                let d = Sha256Digest::parse_canonical(&d_raw)?;
                if kind == "self_confirmed" {
                    self_receipts.insert(gen_u64, d);
                } else {
                    abandoned_receipts.insert(gen_u64, d);
                }
            }
        }

        let last_allocated_raw: i64 = tx
            .query_row(
                "SELECT last_allocated_generation
                 FROM sync_destination_writers
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    local_state.writer_id.to_string(),
                ],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0);
        let last_allocated_generation = u64::try_from(last_allocated_raw).map_err(|_| {
            DurablePublishError::CorruptState("negative last_allocated_generation".into())
        })?;

        let staged_summary = load_staged_generation_summary_on(&tx, &token.destination)?;

        let mut prior_writers: BTreeMap<WriterId, (u64, BTreeMap<u64, Sha256Digest>)> =
            BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT writer_id
                 FROM sync_destination_writers
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id != ?4",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                        local_state.writer_id.to_string(),
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            for w_raw in rows {
                let w = WriterId::parse(&w_raw)
                    .map_err(|e| DurablePublishError::CorruptState(format!("prior writer: {e}")))?;
                let info = load_writer_confirmed_ceiling_and_abandoned_on(
                    &tx,
                    &token.destination,
                    w,
                )?;
                prior_writers.insert(w, info);
            }
        }

        tx.commit()?;
        WriterCheckSnapshot {
            expected_protection_mode,
            self_receipts,
            abandoned_receipts,
            last_allocated_generation,
            staged_summary,
            prior_writers,
            verified_receipts,
        }
    };

    // Validate EVERY visible manifest across ALL writers for compatibility.
    let mut visible_manifests_by_writer: BTreeMap<WriterId, Vec<(u64, ObjectKey, Sha256Digest)>> =
        BTreeMap::new();
    let mut fetched_manifest_bytes: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
    let mut transient_peer_manifests: BTreeMap<ObjectKey, String> = BTreeMap::new();
    for (key, meta) in &dedup_listed {
        let ObjectKey::Manifest {
            writer_id,
            generation,
            ..
        } = *key
        else {
            continue;
        };
        if snap.verified_receipts.get(key) == Some(&meta.digest) {
            visible_manifests_by_writer
                .entry(writer_id)
                .or_default()
                .push((generation, key.clone(), meta.digest.clone()));
            continue;
        }
        let is_unrelated_peer =
            writer_id != local_state.writer_id && !snap.prior_writers.contains_key(&writer_id);
        let bytes = match provider.get(key) {
            Ok(b) => b,
            Err(ProviderError::NotFound { .. }) => continue,
            Err(ProviderError::Transient { reason, .. })
                if allow_transient_peer_errors && is_unrelated_peer =>
            {
                transient_peer_manifests.insert(key.clone(), reason);
                continue;
            }
            Err(e) => return Err(DurablePublishError::Provider(e)),
        };
        let actual_meta = ObjectMeta::from_bytes(&bytes);
        if actual_meta.byte_length != meta.byte_length {
            return Err(DurablePublishError::Format(
                FormatError::ByteLengthMismatch {
                    object_key: key.as_str(),
                    expected: meta.byte_length,
                    actual: actual_meta.byte_length,
                },
            ));
        }
        if actual_meta.digest != meta.digest {
            return Err(DurablePublishError::Format(FormatError::DigestMismatch {
                object_key: key.as_str(),
                expected: meta.digest.as_prefixed_str(),
                actual: actual_meta.digest.as_prefixed_str(),
            }));
        }
        match decode_manifest(
            &token.destination.library_id,
            Some(writer_id),
            key,
            &bytes,
        ) {
            Ok(manifest) => {
                if let Err(err) =
                    validate_protection_mode_for_runtime(manifest.protection_mode, runtime_mode)
                {
                    let detail = err.to_string();
                    pause_destination_unsupported(db, token, &detail)?;
                    return Err(DurablePublishError::RemoteFormatUnsupported {
                        object_key: key.as_str(),
                        detail,
                    });
                }
                if manifest.protection_mode != snap.expected_protection_mode {
                    let detail = FormatError::ProtectionModeMismatch {
                        object_key: key.as_str(),
                        expected: snap.expected_protection_mode,
                        actual: manifest.protection_mode,
                    }
                    .to_string();
                    pause_destination_unsupported(db, token, &detail)?;
                    return Err(DurablePublishError::RemoteFormatUnsupported {
                        object_key: key.as_str(),
                        detail,
                    });
                }
                visible_manifests_by_writer
                    .entry(writer_id)
                    .or_default()
                    .push((generation, key.clone(), actual_meta.digest));
                fetched_manifest_bytes.insert(key.clone(), bytes);
            }
            Err(
                err @ (FormatError::UnsupportedFormatVersion { .. }
                | FormatError::UnsupportedProtectionMode { .. }
                | FormatError::ProtectionModeMismatch { .. }),
            ) => {
                let detail = err.to_string();
                pause_destination_unsupported(db, token, &detail)?;
                return Err(DurablePublishError::RemoteFormatUnsupported {
                    object_key: key.as_str(),
                    detail,
                });
            }
            Err(other) => return Err(DurablePublishError::Format(other)),
        }
    }

    // Detect ALL conflicting/unexplained generations for `local_state.writer_id`:
    // 1. Visible remote manifests not matching our self-confirmed, abandoned, or active staged receipts.
    // 2. Skipped/abandoned allocation slots occupied remotely (even if hidden from list_prefix!).
    // 3. Active staged generation marked conflicted.
    let mut conflicting_keys: BTreeMap<u64, ObjectKey> = BTreeMap::new();
    let mut fork_reason: Option<String> = None;

    if let Some(ref staged) = snap.staged_summary {
        if staged.writer_id == local_state.writer_id && staged.status == "conflicted" {
            conflicting_keys.insert(staged.generation, staged.manifest_key.clone());
            fork_reason = Some(format!(
                "staged generation {} for writer {} is marked conflicted",
                staged.generation, local_state.writer_id
            ));
        }
    }

    if let Some(remote_entries) = visible_manifests_by_writer.get(&local_state.writer_id) {
        for (remote_gen, remote_key, remote_digest) in remote_entries {
            if let Some(expected_digest) = snap.self_receipts.get(remote_gen) {
                if expected_digest != remote_digest {
                    conflicting_keys.insert(*remote_gen, remote_key.clone());
                    fork_reason.get_or_insert_with(|| {
                        format!(
                            "divergent remote digest at {remote_key}: receipt={expected_digest}, remote={remote_digest}"
                        )
                    });
                }
                continue;
            }
            if let Some(abandoned_digest) = snap.abandoned_receipts.get(remote_gen) {
                if abandoned_digest != remote_digest {
                    conflicting_keys.insert(*remote_gen, remote_key.clone());
                    fork_reason.get_or_insert_with(|| {
                        format!(
                            "competing remote manifest at abandoned slot {remote_key}: abandoned={abandoned_digest}, remote={remote_digest}"
                        )
                    });
                }
                continue;
            }
            if let Some(ref staged) = snap.staged_summary {
                if staged.writer_id == local_state.writer_id && staged.generation == *remote_gen {
                    if staged.manifest_digest != *remote_digest {
                        conflicting_keys.insert(*remote_gen, remote_key.clone());
                        fork_reason.get_or_insert_with(|| {
                            format!(
                                "competing remote manifest at {remote_key}: staged={}, remote={remote_digest}",
                                staged.manifest_digest
                            )
                        });
                    }
                    continue;
                }
            }
            conflicting_keys.insert(*remote_gen, remote_key.clone());
            fork_reason.get_or_insert_with(|| {
                format!(
                    "unexplained remote generation {remote_gen} ({remote_key}) for writer {}",
                    local_state.writer_id
                )
            });
        }
    }

    // Bounded allocation consistency check (O(1)): reject an inconsistent
    // `last_allocated_generation` that exceeds the wire ceiling or the highest
    // accounted receipt/staged generation instead of iterating `1..=alloc`.
    if snap.last_allocated_generation > MAX_WIRE_INT {
        return Err(DurablePublishError::CorruptState(format!(
            "last_allocated_generation {} exceeds MAX_WIRE_INT ({MAX_WIRE_INT})",
            snap.last_allocated_generation
        )));
    }
    let highest_accounted = snap
        .self_receipts
        .keys()
        .copied()
        .chain(snap.abandoned_receipts.keys().copied())
        .chain(
            snap.staged_summary
                .as_ref()
                .filter(|s| s.writer_id == local_state.writer_id)
                .map(|s| s.generation),
        )
        .max()
        .unwrap_or(0);
    if snap.last_allocated_generation > highest_accounted {
        return Err(DurablePublishError::CorruptState(format!(
            "inconsistent last_allocated_generation {} exceeds highest accounted generation {} for writer {}",
            snap.last_allocated_generation, highest_accounted, local_state.writer_id
        )));
    }

    // Check every explicitly recorded abandoned slot via `confirmation_status`
    // (O(|abandoned_receipts|)) so hidden competing generations cannot be skipped.
    for (&slot_gen, expected_abandoned) in &snap.abandoned_receipts {
        let slot_key = ObjectKey::manifest(
            token.destination.library_id.clone(),
            local_state.writer_id,
            slot_gen,
        )?;
        match provider.confirmation_status(&slot_key)? {
            ConfirmationStatus::Missing => {}
            ConfirmationStatus::Confirmed { meta } => {
                if meta.digest != *expected_abandoned {
                    conflicting_keys.insert(slot_gen, slot_key.clone());
                    fork_reason.get_or_insert_with(|| {
                        format!(
                            "occupied abandoned generation {slot_gen} ({slot_key}) confirmed remotely with digest {}",
                            meta.digest
                        )
                    });
                }
            }
            ConfirmationStatus::Staged { meta, .. } => {
                if meta.digest != *expected_abandoned {
                    conflicting_keys.insert(slot_gen, slot_key.clone());
                    fork_reason.get_or_insert_with(|| {
                        format!(
                            "occupied abandoned generation {slot_gen} ({slot_key}) staged remotely with digest {}",
                            meta.digest
                        )
                    });
                }
            }
            ConfirmationStatus::Failed { .. } => {
                if let Some(meta) = provider.head(&slot_key)? {
                    if meta.digest != *expected_abandoned {
                        conflicting_keys.insert(slot_gen, slot_key.clone());
                        fork_reason.get_or_insert_with(|| {
                            format!(
                                "divergent remote generation {slot_gen} ({slot_key}) at abandoned slot"
                            )
                        });
                    }
                }
            }
        }
    }

    let mut direct_fork = None;
    if let Some(reason) = fork_reason {
        let old_writer = local_state.writer_id;

        // Credit our own already-confirmed active staged generation first (or
        // fail closed if still in flight) before planning rotation.
        let mut newly_confirmed_gen = 0u64;
        if let Some(ref staged) = snap.staged_summary {
            if staged.writer_id == old_writer && staged.status != "conflicted" {
                match observe_and_confirm_staged_with_abort(
                    db,
                    token,
                    runtime_mode,
                    provider,
                    None,
                    abort_flag,
                )? {
                    ConfirmOutcome::Confirmed { generation, .. } => {
                        newly_confirmed_gen = generation;
                    }
                    ConfirmOutcome::NoStagedGeneration
                    | ConfirmOutcome::GenerationConflict { .. } => {}
                    ConfirmOutcome::PendingConfirmation { .. }
                    | ConfirmOutcome::NeedsRetry { .. } => {
                        if is_exact_staged_manifest_in_flight(provider, staged)? {
                            return Err(DurablePublishError::PriorStagePendingResolution {
                                writer_id: staged.writer_id,
                                generation: staged.generation,
                                object_key: staged.manifest_key.as_str(),
                            });
                        }
                    }
                }
            }
        }

        let mut branches_to_merge: Vec<VerifiedRemoteBranch> = Vec::new();
        for conflict_key in conflicting_keys.values() {
            let expected_meta = match dedup_listed.get(conflict_key).cloned() {
                Some(m) => Some(m),
                None => provider.head(conflict_key)?,
            };
            let branch = verify_and_reconstruct_specific_branch(
                db,
                token,
                runtime_mode,
                snap.expected_protection_mode,
                provider,
                &token.destination.library_id,
                old_writer,
                conflict_key,
                expected_meta.as_ref(),
                fetched_manifest_bytes.get(conflict_key).map(Vec::as_slice),
            )?;
            branches_to_merge.push(branch);
        }

        let max_self_confirmed = snap
            .self_receipts
            .keys()
            .copied()
            .max()
            .unwrap_or(0)
            .max(newly_confirmed_gen);
        let rescued_shadowed_conflict = branches_to_merge
            .iter()
            .any(|b| b.generation < max_self_confirmed);

        direct_fork = Some(PlannedDirectFork {
            old_writer,
            reason,
            branches: branches_to_merge,
            rescued_shadowed_conflict,
        });
    }

    // Plan reconciliation of any prior writer of this destination that advanced
    // remotely past our recorded receipts (without committing yet!).
    let mut prior_writer_branches = Vec::new();
    for (prior_writer, (recorded_max, prior_abandoned)) in snap.prior_writers {
        ensure_no_live_unsuperseded_abandoned_manifest(
            provider,
            &token.destination.library_id,
            prior_writer,
            recorded_max,
            &prior_abandoned,
        )?;

        let Some(remote_entries) = visible_manifests_by_writer.get(&prior_writer) else {
            continue;
        };
        let remote_max = remote_entries.iter().map(|(g, _, _)| *g).max().unwrap_or(0);
        if remote_max <= recorded_max {
            continue;
        }
        let Some(branch) = verify_and_reconstruct_remote_branch(
            db,
            token,
            runtime_mode,
            snap.expected_protection_mode,
            provider,
            &token.destination.library_id,
            prior_writer,
            &fetched_manifest_bytes,
        )?
        else {
            continue;
        };
        if branch.generation <= recorded_max {
            continue;
        }
        if prior_abandoned.get(&branch.generation) == Some(&branch.manifest_digest) {
            return Err(DurablePublishError::PriorStagePendingResolution {
                writer_id: prior_writer,
                generation: branch.generation,
                object_key: branch.manifest_key.as_str(),
            });
        }
        prior_writer_branches.push(branch);
    }

    Ok(PlannedRemoteCheck {
        active_writer: local_state.writer_id,
        direct_fork,
        prior_writer_branches,
        abandoned_stale_staged_generation,
        dedup_listed,
        fetched_manifest_bytes,
        transient_peer_manifests,
    })
}

/// Merge one verified remote peer's latest complete generation into local
/// `sync_*` history tables and record its verified remote blobs without
/// downloading book files or minting local dirty edits.
///
/// Always checks remote compatibility, direct writer forks, AND relayed history
/// belonging to our current writer inside `peer_writer`'s full view BEFORE
/// calling `merge_into`, rotating atomically first if a fork is detected so
/// unpublished local edits are never superseded and lost.
pub fn merge_verified_remote_peer<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    peer_writer: WriterId,
) -> DurablePublishResult<Option<u64>> {
    // 1. Always run full remote compatibility & direct writer-fork checks first.
    let mut remote_check =
        check_remote_compatibility_and_forks(db, token, runtime_mode, provider)?;

    // 2. Credit our own already-confirmed active staged generation BEFORE
    //    checking `peer_writer` for relayed history so a peer relaying our own
    //    unobserved confirmed generation is never misclassified as a fork.
    if load_staged_generation_summary(db, &token.destination)?.is_some() {
        if let ConfirmOutcome::GenerationConflict { .. } =
            observe_and_confirm_staged(db, token, runtime_mode, provider, None)?
        {
            remote_check =
                check_remote_compatibility_and_forks(db, token, runtime_mode, provider)?;
        }
    }
    let current_writer = remote_check.active_writer;

    let expected_protection_mode = {
        let conn = db.reader();
        let active = verify_active_binding_on(&conn, token, runtime_mode)?;
        ProtectionMode::parse(&active.protection_mode)
            .map_err(|e| DurablePublishError::CorruptState(format!("destination mode: {e}")))?
    };

    let branch = match verify_and_reconstruct_remote_branch(
        db,
        token,
        runtime_mode,
        expected_protection_mode,
        provider,
        &token.destination.library_id,
        peer_writer,
        &BTreeMap::new(),
    ) {
        Ok(b) => b,
        Err(DurablePublishError::Reconstruct(ReconstructError::Format(
            err @ (FormatError::UnsupportedFormatVersion { .. }
            | FormatError::UnsupportedProtectionMode { .. }
            | FormatError::ProtectionModeMismatch { .. }),
        ))) => {
            let detail = err.to_string();
            pause_destination_unsupported(db, token, &detail)?;
            return Err(DurablePublishError::RemoteFormatUnsupported {
                object_key: ObjectKey::writer_manifests_prefix(
                    &token.destination.library_id,
                    peer_writer,
                ),
                detail,
            });
        }
        Err(other) => return Err(other),
    };

    let Some(branch) = branch else {
        return Ok(None);
    };
    let gen = branch.generation;

    // 3. Check for RELAYED fork history authored by our `current_writer` inside
    //    `peer_writer`'s full view BEFORE merging!
    let relayed_fork_reason = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let local_state = load_replica_state_on(&tx)?;
        let dirty = list_dirty_revisions_on(&tx)?;
        tx.commit()?;
        detect_relayed_writer_fork(current_writer, &local_state, &dirty, &branch.state)
    };

    if let Some(reason) = relayed_fork_reason {
        // If our own exact active staged manifest for `current_writer` is still
        // `Staged` or `Confirmed` remotely (for example manifest/chunks arrived
        // before a blob finished confirming and a peer relayed our own
        // in-flight generation), fail closed rather than rotating and
        // double-counting our own staged edits/reviews!
        if let Some(active_staged) = load_staged_generation_summary(db, &token.destination)? {
            if active_staged.writer_id == current_writer
                && is_exact_staged_manifest_in_flight(provider, &active_staged)?
            {
                return Err(DurablePublishError::PriorStagePendingResolution {
                    writer_id: active_staged.writer_id,
                    generation: active_staged.generation,
                    object_key: active_staged.manifest_key.as_str(),
                });
            }
        }

        let _ = rotate_abandon_and_merge_branches(
            db,
            token,
            runtime_mode,
            provider,
            current_writer,
            std::slice::from_ref(&branch),
            false,
        )?;
        log::info!("sync::publish: rotated {current_writer} before peer merge ({reason})");
        return Ok(Some(gen));
    }

    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    let current_local = load_local_state_opt_on(&tx)?
        .ok_or_else(|| DurablePublishError::CorruptState("sync_local_state missing".into()))?;
    if current_local.writer_id != current_writer {
        return Err(DurablePublishError::ConcurrentStateChange {
            detail: "writer rotated concurrently before peer merge".to_string(),
        });
    }
    let local_state = load_replica_state_on(&tx)?;
    let dirty = list_dirty_revisions_on(&tx)?;
    if let Some(reason) =
        detect_relayed_writer_fork(current_writer, &local_state, &dirty, &branch.state)
    {
        return Err(DurablePublishError::ConcurrentStateChange {
            detail: format!("relayed fork emerged concurrently before peer merge: {reason}"),
        });
    }
    let _ = merge_remote_branch_in_tx(&tx, &token.destination, &branch, now)?;
    tx.commit()?;
    Ok(Some(gen))
}

// -----------------------------------------------------------------------------
// Phase 2: Atomic Snapshot, Independent Blob Pinning, Invalidation & Staging
// -----------------------------------------------------------------------------

fn is_staged_generation_invalidated<P: SyncObjectProvider>(
    db: &Db,
    staged: &StagedGenerationSummary,
    objects: &[StagedObjectRow],
    provider: &P,
) -> DurablePublishResult<bool> {
    let blob_objects: Vec<&StagedObjectRow> = objects
        .iter()
        .filter(|o| o.object_kind == "blob")
        .collect();
    if blob_objects.is_empty() {
        return Ok(false);
    }

    let manifest_status = provider.confirmation_status(&staged.manifest_key)?;
    let manifest_unsubmitted = matches!(
        manifest_status,
        ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. }
    ) && provider.head(&staged.manifest_key)?.is_none();

    let live_digests: BTreeSet<String> = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let current_state = load_replica_state_on(&tx)?;
        tx.commit()?;
        current_state
            .project()
            .content_refs
            .into_iter()
            .map(|r| r.digest)
            .collect()
    };

    for blob in blob_objects {
        let digest_str = blob.digest.as_prefixed_str();
        if live_digests.contains(&digest_str) {
            continue;
        }
        let remote_status = provider.confirmation_status(&blob.object_key)?;
        // If a non-live blob FAILED or is MISSING remotely, the incomplete
        // generation MUST be superseded by a higher generation carrying the
        // deletion tombstone (never retrying deleted bytes), even if the
        // manifest was already Staged or Confirmed out-of-order!
        if matches!(
            remote_status,
            ConfirmationStatus::Failed { .. } | ConfirmationStatus::Missing
        ) {
            return Ok(true);
        }
        if manifest_unsubmitted && !matches!(remote_status, ConfirmationStatus::Confirmed { .. }) {
            return Ok(true);
        }
        if let Some(ref rel) = blob.pinned_rel_path {
            validate_pinned_rel_path(rel)?;
            if !db.data_dir.join(rel).exists()
                && !matches!(remote_status, ConfirmationStatus::Confirmed { .. })
            {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

fn abandon_staged_generation(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    expected_writer: WriterId,
    expected_generation: u64,
) -> DurablePublishResult<bool> {
    let now = chrono::Utc::now().timestamp_millis();
    let retired_pins = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let Some(current) = load_staged_generation_summary_on(&tx, &token.destination)? else {
            return Ok(false);
        };
        if current.writer_id != expected_writer || current.generation != expected_generation {
            return Ok(false);
        }
        record_abandoned_receipt_in_tx(
            &tx,
            &token.destination,
            current.writer_id,
            current.generation,
            &current.manifest_key,
            &current.manifest_digest,
            now,
        )?;
        let retired = delete_staged_rows_in_tx(&tx, &token.destination)?;
        tx.commit()?;
        retired
    };
    remove_owned_pinned_files(&db.data_dir, &retired_pins);
    Ok(true)
}

/// Pin a book file into an independent owned file under `.sync-staging/blobs/`
/// using a single-pass bounded 64 KiB copy-and-verify (never hard-linking a
/// mutable source path!).
fn pin_book_file_blob(
    data_dir: &Path,
    source_abs_path: &Path,
    key: &ObjectKey,
    expected_digest: &Sha256Digest,
    expected_length: u64,
) -> DurablePublishResult<(String, PathBuf)> {
    if !source_abs_path.exists() {
        return Err(DurablePublishError::Publish(
            PublishError::MissingLocalBlob {
                digest: expected_digest.as_prefixed_str(),
                byte_length: expected_length,
            },
        ));
    }

    let staging_dir = data_dir.join(STAGING_BLOBS_REL_DIR);
    fs::create_dir_all(&staging_dir)?;
    let pin_id = Uuid::new_v4();
    let tmp_path = staging_dir.join(format!(".pin-{pin_id}.tmp"));
    let final_name = format!("pin-{pin_id}.blob");
    let final_rel = format!("{STAGING_BLOBS_REL_DIR}/{final_name}");
    let final_path = staging_dir.join(&final_name);

    let copy_res = (|| -> DurablePublishResult<()> {
        let _ = stream_verify_and_optionally_copy_blob(
            key,
            source_abs_path,
            Some(&tmp_path),
            expected_digest,
            expected_length,
        )?;
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();

    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_file(&final_path);
        return Err(e);
    }

    Ok((final_rel, final_path))
}

fn pin_cover_blob(
    data_dir: &Path,
    cover_bytes: &[u8],
    key: &ObjectKey,
    expected_digest: &Sha256Digest,
    expected_length: u64,
) -> DurablePublishResult<(String, PathBuf)> {
    let meta = ObjectMeta::from_bytes(cover_bytes);
    if meta.byte_length != expected_length || meta.digest != *expected_digest {
        return Err(DurablePublishError::Publish(
            PublishError::LocalBlobMismatch {
                digest: expected_digest.as_prefixed_str(),
                expected_length,
                actual_digest: meta.digest.as_prefixed_str(),
                actual_length: meta.byte_length,
            },
        ));
    }
    check_blob_payload_allowed(key, cover_bytes)?;

    let staging_dir = data_dir.join(STAGING_BLOBS_REL_DIR);
    fs::create_dir_all(&staging_dir)?;
    let pin_id = Uuid::new_v4();
    let tmp_path = staging_dir.join(format!(".pin-{pin_id}.tmp"));
    let final_name = format!("pin-{pin_id}.blob");
    let final_rel = format!("{STAGING_BLOBS_REL_DIR}/{final_name}");
    let final_path = staging_dir.join(&final_name);

    let write_res: DurablePublishResult<()> = (|| {
        let mut output = File::create(&tmp_path)?;
        output.write_all(cover_bytes)?;
        output.flush()?;
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_file(&final_path);
        return Err(e);
    }
    Ok((final_rel, final_path))
}

/// Snapshot local state atomically and persist one pinned in-flight generation
/// per destination, or resume an existing valid staged generation verbatim.
///
/// - Enforces remote compatibility & writer-fork checks before staging.
/// - Holds NO SQLite write lock during hashing, chunk encoding, or blob pinning.
/// - Compares current state against THIS destination's own
///   `last_synced_state_digest` (in addition to `sync_dirty_revisions`) so
///   pausing/resuming across destinations never skips edits confirmed elsewhere.
/// - Never reads or pins blobs already in `sync_known_remote_blobs` or remotely
///   confirmed via `head` / `confirmation_status == Confirmed`.
/// - Abandons invalidated unpublished imports (including async blob failure
///   with a pending manifest) without reusing their generation number.
pub fn stage_or_resume_local<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
) -> DurablePublishResult<StageLocalOutcome> {
    let _ = check_remote_compatibility_and_forks(db, token, runtime_mode, provider)?;
    stage_or_resume_local_inner(db, token, runtime_mode, provider)
}

fn stage_or_resume_local_inner<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
) -> DurablePublishResult<StageLocalOutcome> {
    let mut abandoned_invalidated_generation = None;

    // Step 1: Check for an existing staged generation.
    let existing_staged = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let staged = load_staged_generation_summary_on(&tx, &token.destination)?;
        let objects = if staged.is_some() {
            load_staged_objects_on(&tx, &token.destination)?
        } else {
            Vec::new()
        };
        tx.commit()?;
        staged.map(|s| (s, objects))
    };

    if let Some((staged, objects)) = existing_staged {
        if is_staged_generation_invalidated(db, &staged, &objects, provider)? {
            if abandon_staged_generation(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
            )? {
                abandoned_invalidated_generation = Some(staged.generation);
            }
        } else {
            return Ok(StageLocalOutcome::ResumedExisting(staged));
        }
    }

    // Step 2: Take ONE consistent WAL read snapshot (zero write lock!).
    struct WriterGenerationRow {
        last_allocated: i64,
        last_confirmed: i64,
        manifest_key: Option<String>,
        manifest_bytes: Option<Vec<u8>>,
    }

    struct Snapshot {
        local_state: LocalSyncState,
        protection_mode: ProtectionMode,
        replica_state: ReplicaState,
        dirty_revisions: Vec<DirtyRevision>,
        previous_manifest: Option<LibraryManifest>,
        last_allocated_generation: u64,
        last_confirmed_generation: u64,
        last_synced_state_digest: Option<Sha256Digest>,
        known_remote_blobs: BTreeMap<Sha256Digest, u64>,
    }

    let snapshot = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let active_dest = verify_active_binding_on(&tx, token, runtime_mode)?;
        let protection_mode = ProtectionMode::parse(&active_dest.protection_mode)?;
        let local_state = load_local_state_opt_on(&tx)?
            .ok_or_else(|| DurablePublishError::CorruptState("sync_local_state missing".into()))?;
        if local_state.capture_state != CaptureState::Active {
            return Err(DurablePublishError::CaptureNotReady {
                state: local_state.capture_state,
            });
        }
        if let Some(staged) = load_staged_generation_summary_on(&tx, &token.destination)? {
            tx.commit()?;
            return Ok(StageLocalOutcome::ResumedExisting(staged));
        }

        let replica_state = load_replica_state_on(&tx)?;
        let dirty_revisions = list_dirty_revisions_on(&tx)?;

        let writer_row: Option<WriterGenerationRow> = tx
            .query_row(
                "SELECT last_allocated_generation, last_confirmed_generation,
                        last_confirmed_manifest_key, last_confirmed_manifest_bytes
                 FROM sync_destination_writers
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    local_state.writer_id.to_string(),
                ],
                |r| {
                    Ok(WriterGenerationRow {
                        last_allocated: r.get(0)?,
                        last_confirmed: r.get(1)?,
                        manifest_key: r.get(2)?,
                        manifest_bytes: r.get(3)?,
                    })
                },
            )
            .optional()?;

        let (last_allocated_generation, last_confirmed_generation, previous_manifest) =
            match writer_row {
                Some(row) => {
                    let alloc_u64 = u64::try_from(row.last_allocated).map_err(|_| {
                        DurablePublishError::CorruptState("negative last_allocated_generation".into())
                    })?;
                    let conf_u64 = u64::try_from(row.last_confirmed).map_err(|_| {
                        DurablePublishError::CorruptState("negative last_confirmed_generation".into())
                    })?;
                    let prev = match (row.manifest_key, row.manifest_bytes) {
                        (Some(k), Some(b)) => {
                            let parsed_key = ObjectKey::parse(&k)?;
                            Some(decode_manifest(
                                &token.destination.library_id,
                                Some(local_state.writer_id),
                                &parsed_key,
                                &b,
                            )?)
                        }
                        _ => None,
                    };
                    (alloc_u64, conf_u64, prev)
                }
                None => (0, 0, None),
            };

        let last_synced_raw: Option<String> = tx
            .query_row(
                "SELECT last_synced_state_digest
                 FROM sync_destinations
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
        let last_synced_state_digest = last_synced_raw
            .map(|raw| Sha256Digest::parse_canonical(&raw))
            .transpose()?;

        let mut known_remote_blobs = BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT digest, byte_length
                 FROM sync_known_remote_blobs
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            for (d_raw, len_i64) in rows {
                let d = Sha256Digest::parse_canonical(&d_raw)?;
                let len = u64::try_from(len_i64).map_err(|_| {
                    DurablePublishError::CorruptState("negative known blob byte_length".into())
                })?;
                known_remote_blobs.insert(d, len);
            }
        }

        tx.commit()?;
        Snapshot {
            local_state,
            protection_mode,
            replica_state,
            dirty_revisions,
            previous_manifest,
            last_allocated_generation,
            last_confirmed_generation,
            last_synced_state_digest,
            known_remote_blobs,
        }
    };

    let state_is_empty = replica_state_is_empty(&snapshot.replica_state);
    let current_state_fp = compute_state_fingerprint(&snapshot.replica_state)?;

    if snapshot.dirty_revisions.is_empty() {
        if state_is_empty {
            return Ok(StageLocalOutcome::UpToDate);
        }
        if snapshot.last_synced_state_digest.as_ref() == Some(&current_state_fp) {
            return Ok(StageLocalOutcome::UpToDate);
        }
    }

    let prev_max_gen = snapshot
        .last_allocated_generation
        .max(snapshot.last_confirmed_generation);
    let planned_generation = if prev_max_gen == 0 {
        next_generation(None)?
    } else {
        next_generation(Some(prev_max_gen))?
    };

    let projected_live_book_ids: BTreeSet<String> = snapshot
        .replica_state
        .project()
        .books
        .keys()
        .cloned()
        .collect();
    let mut file_books_by_digest: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut cover_books_by_digest: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (book_id, book) in &snapshot.replica_state.books {
        if !projected_live_book_ids.contains(book_id) {
            continue;
        }
        file_books_by_digest
            .entry(book.file_ref.digest.clone())
            .or_default()
            .push(book_id.clone());
        if let Some(ref cover) = book.cover_ref {
            cover_books_by_digest
                .entry(cover.digest.clone())
                .or_default()
                .push(book_id.clone());
        }
    }

    // Step 3: Plan and pin ONLY newly required blobs OUTSIDE any SQLite write lock.
    let mut discovered_remote_blobs: Vec<(Sha256Digest, u64, ObjectKey)> = Vec::new();
    let mut pinned_rel_by_digest: BTreeMap<Sha256Digest, String> = BTreeMap::new();
    let mut newly_created_pins: Vec<String> = Vec::new();
    let mut pinned_blob_reads: usize = 0;

    let plan_res = plan_publication_with_resolver_and_mode(
        &token.destination.library_id,
        snapshot.local_state.writer_id,
        planned_generation,
        &snapshot.replica_state,
        snapshot.previous_manifest.as_ref(),
        &snapshot.known_remote_blobs,
        snapshot.protection_mode,
        |blob_ref| {
            // Check remote confirmation (head first, then confirmation_status
            // == Confirmed when temporarily hidden under partial visibility).
            if is_blob_remotely_confirmed(provider, blob_ref)
                .map_err(|e| map_durable_to_publish_err(e, &blob_ref.digest.as_prefixed_str()))?
            {
                discovered_remote_blobs.push((
                    blob_ref.digest.clone(),
                    blob_ref.byte_length,
                    blob_ref.object_key.clone(),
                ));
                return Ok(None);
            }

            let digest_str = blob_ref.digest.as_prefixed_str();

            if let Some(book_ids) = file_books_by_digest.get(&digest_str) {
                for book_id in book_ids {
                    let rel_path: Option<String> = {
                        let conn = db.reader();
                        conn.query_row(
                            "SELECT file_path FROM books WHERE id = ?1",
                            params![book_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| PublishError::LocalBlobIo {
                            digest: digest_str.clone(),
                            detail: format!("query file_path for {book_id}: {e}"),
                        })?
                    };
                    let Some(rel_path) = rel_path else {
                        continue;
                    };
                    let abs_path = db.resolve_path(&rel_path);
                    if !abs_path.exists() {
                        continue;
                    }
                    pinned_blob_reads += 1;
                    let (rel_pin, abs_pin) = pin_book_file_blob(
                        &db.data_dir,
                        &abs_path,
                        &blob_ref.object_key,
                        &blob_ref.digest,
                        blob_ref.byte_length,
                    )
                    .map_err(|e| map_durable_to_publish_err(e, &digest_str))?;
                    newly_created_pins.push(rel_pin.clone());
                    pinned_rel_by_digest.insert(blob_ref.digest.clone(), rel_pin);
                    return Ok(Some(BlobPayloadSource::PinnedFile(abs_pin)));
                }
            }

            if let Some(book_ids) = cover_books_by_digest.get(&digest_str) {
                for book_id in book_ids {
                    let row: Option<(Option<Vec<u8>>, Option<String>)> = {
                        let conn = db.reader();
                        conn.query_row(
                            "SELECT cover_data, cover_path FROM books WHERE id = ?1",
                            params![book_id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .map_err(|e| PublishError::LocalBlobIo {
                            digest: digest_str.clone(),
                            detail: format!("query cover for {book_id}: {e}"),
                        })?
                    };
                    let Some((cover_data, cover_path)) = row else {
                        continue;
                    };
                    let cover_bytes = match cover_data.filter(|b| !b.is_empty()) {
                        Some(b) => Some(b),
                        None => match cover_path.as_deref() {
                            Some(cp) if cp != "none" && !cp.is_empty() => {
                                fs::read(db.resolve_path(cp)).ok().filter(|b| !b.is_empty())
                            }
                            _ => None,
                        },
                    };
                    let Some(bytes) = cover_bytes else {
                        continue;
                    };
                    pinned_blob_reads += 1;
                    let (rel_pin, abs_pin) = pin_cover_blob(
                        &db.data_dir,
                        &bytes,
                        &blob_ref.object_key,
                        &blob_ref.digest,
                        blob_ref.byte_length,
                    )
                    .map_err(|e| map_durable_to_publish_err(e, &digest_str))?;
                    newly_created_pins.push(rel_pin.clone());
                    pinned_rel_by_digest.insert(blob_ref.digest.clone(), rel_pin);
                    return Ok(Some(BlobPayloadSource::PinnedFile(abs_pin)));
                }
            }

            Err(PublishError::MissingLocalBlob {
                digest: digest_str,
                byte_length: blob_ref.byte_length,
            })
        },
    );

    let plan = match plan_res {
        Ok(p) => p,
        Err(e) => {
            remove_owned_pinned_files(&db.data_dir, &newly_created_pins);
            return Err(DurablePublishError::Publish(e));
        }
    };

    // Step 4: Persist atomically inside ONE short `BEGIN IMMEDIATE` transaction.
    let now = chrono::Utc::now().timestamp_millis();
    let persist_res: DurablePublishResult<StagedGenerationSummary> = (|| {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let current_local = load_local_state_opt_on(&tx)?
            .ok_or_else(|| DurablePublishError::CorruptState("sync_local_state missing".into()))?;
        if current_local.capture_state != CaptureState::Active {
            return Err(DurablePublishError::CaptureNotReady {
                state: current_local.capture_state,
            });
        }
        if current_local.writer_id != snapshot.local_state.writer_id
            || current_local.install_token != snapshot.local_state.install_token
        {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "writer identity rotated while preparing publication".to_string(),
            });
        }
        if load_staged_generation_summary_on(&tx, &token.destination)?.is_some() {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "another staged generation was created concurrently".to_string(),
            });
        }

        let current_alloc: i64 = tx
            .query_row(
                "SELECT last_allocated_generation
                 FROM sync_destination_writers
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    snapshot.local_state.writer_id.to_string(),
                ],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if current_alloc.max(0) as u64 != snapshot.last_allocated_generation {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "last_allocated_generation advanced concurrently".to_string(),
            });
        }

        record_remote_blobs_in_tx(&tx, &token.destination, &discovered_remote_blobs, now)?;

        tx.execute(
            "INSERT INTO sync_destination_writers
               (provider, account_id, library_id, writer_id,
                last_allocated_generation, last_confirmed_generation, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)
             ON CONFLICT(provider, account_id, library_id, writer_id) DO UPDATE SET
               last_allocated_generation = MAX(last_allocated_generation, excluded.last_allocated_generation),
               updated_at = excluded.updated_at",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                snapshot.local_state.writer_id.to_string(),
                planned_generation as i64,
                now,
            ],
        )?;

        tx.execute(
            "INSERT INTO sync_staged_generations
               (provider, account_id, library_id, binding_epoch, writer_id, generation,
                manifest_key, manifest_digest, manifest_length, manifest_bytes,
                state_fingerprint, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'staged', ?12, ?12)",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                token.binding_epoch as i64,
                snapshot.local_state.writer_id.to_string(),
                planned_generation as i64,
                plan.manifest_object.key.as_str(),
                plan.manifest_object.meta.digest.as_prefixed_str(),
                plan.manifest_object.meta.byte_length as i64,
                plan.manifest_object.bytes.as_slice(),
                current_state_fp.as_prefixed_str(),
                now,
            ],
        )?;

        for blob in &plan.blobs_to_upload {
            let rel_path = pinned_rel_by_digest
                .get(&blob.meta.digest)
                .ok_or_else(|| {
                    DurablePublishError::CorruptState("missing owned pin path for planned blob".into())
                })?;
            validate_pinned_rel_path(rel_path)?;
            tx.execute(
                "INSERT INTO sync_staged_objects
                   (provider, account_id, library_id, object_key, object_kind, digest,
                    byte_length, payload_bytes, pinned_rel_path, upload_state,
                    transfer_id, last_error, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'blob', ?5, ?6, NULL, ?7, 'not_started', NULL, NULL, ?8)",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    blob.key.as_str(),
                    blob.meta.digest.as_prefixed_str(),
                    blob.meta.byte_length as i64,
                    rel_path,
                    now,
                ],
            )?;
        }

        for chunk in &plan.chunks_to_upload {
            tx.execute(
                "INSERT INTO sync_staged_objects
                   (provider, account_id, library_id, object_key, object_kind, digest,
                    byte_length, payload_bytes, pinned_rel_path, upload_state,
                    transfer_id, last_error, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'chunk', ?5, ?6, ?7, NULL, 'not_started', NULL, NULL, ?8)",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    chunk.key.as_str(),
                    chunk.meta.digest.as_prefixed_str(),
                    chunk.meta.byte_length as i64,
                    chunk.bytes.as_slice(),
                    now,
                ],
            )?;
        }

        tx.execute(
            "INSERT INTO sync_staged_objects
               (provider, account_id, library_id, object_key, object_kind, digest,
                byte_length, payload_bytes, pinned_rel_path, upload_state,
                transfer_id, last_error, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'manifest', ?5, ?6, NULL, NULL, 'not_started', NULL, NULL, ?7)",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                plan.manifest_object.key.as_str(),
                plan.manifest_object.meta.digest.as_prefixed_str(),
                plan.manifest_object.meta.byte_length as i64,
                now,
            ],
        )?;

        for rev in &snapshot.dirty_revisions {
            tx.execute(
                "INSERT INTO sync_staged_revisions
                   (provider, account_id, library_id, domain, entity_id, secondary_id,
                    field, writer_id, counter, revision_seq, included_review_delta)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    domain_as_str(rev.domain),
                    rev.entity_id,
                    rev.secondary_id,
                    rev.field,
                    rev.writer_id.to_string(),
                    rev.counter as i64,
                    rev.revision_seq as i64,
                    rev.unpublished_review_delta as i64,
                ],
            )?;
        }

        tx.commit()?;
        Ok(StagedGenerationSummary {
            writer_id: snapshot.local_state.writer_id,
            generation: planned_generation,
            manifest_key: plan.manifest_object.key,
            manifest_digest: plan.manifest_object.meta.digest,
            manifest_length: plan.manifest_object.meta.byte_length,
            staged_blobs: plan.blobs_to_upload.len(),
            staged_chunks: plan.chunks_to_upload.len(),
            staged_revisions: snapshot.dirty_revisions.len(),
            reused_blobs: plan.reused_blobs.len(),
            reused_chunks: plan.reused_chunks.len(),
            status: "staged".to_string(),
        })
    })();

    match persist_res {
        Ok(summary) => Ok(StageLocalOutcome::StagedNew {
            summary,
            abandoned_invalidated_generation,
            pinned_blob_reads,
        }),
        Err(e) => {
            remove_owned_pinned_files(&db.data_dir, &newly_created_pins);
            Err(e)
        }
    }
}

fn map_durable_to_publish_err(err: DurablePublishError, digest: &str) -> PublishError {
    match err {
        DurablePublishError::Publish(pe) => pe,
        DurablePublishError::Format(fe) => PublishError::Format(fe),
        DurablePublishError::Provider(pe) => PublishError::Provider(pe),
        other => PublishError::LocalBlobIo {
            digest: digest.to_string(),
            detail: other.to_string(),
        },
    }
}

// -----------------------------------------------------------------------------
// Phase 3: Upload Staged Dependencies (Blobs & Chunks First, Manifest Last)
// -----------------------------------------------------------------------------

struct StagedObjectUpdate<'a> {
    expected_writer: WriterId,
    expected_generation: u64,
    object_key: &'a ObjectKey,
    upload_state: &'a str,
    transfer_id: Option<u64>,
    last_error: Option<&'a str>,
}

fn update_staged_object_state(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    update: StagedObjectUpdate<'_>,
) -> DurablePublishResult<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    let Some(staged) = load_staged_generation_summary_on(&tx, &token.destination)? else {
        return Err(DurablePublishError::ConcurrentStateChange {
            detail: "staged generation disappeared during upload".to_string(),
        });
    };
    if staged.writer_id != update.expected_writer || staged.generation != update.expected_generation
    {
        return Err(DurablePublishError::ConcurrentStateChange {
            detail: "staged generation changed during upload".to_string(),
        });
    }
    tx.execute(
        "UPDATE sync_staged_objects
         SET upload_state = ?1, transfer_id = ?2, last_error = ?3, updated_at = ?4
         WHERE provider = ?5 AND account_id = ?6 AND library_id = ?7 AND object_key = ?8",
        params![
            update.upload_state,
            update.transfer_id.map(|t| t as i64),
            update.last_error,
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
            update.object_key.as_str(),
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn update_staged_generation_status(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    expected_writer: WriterId,
    expected_generation: u64,
    status: &str,
) -> DurablePublishResult<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    let Some(staged) = load_staged_generation_summary_on(&tx, &token.destination)? else {
        return Ok(());
    };
    if staged.writer_id != expected_writer || staged.generation != expected_generation {
        return Ok(());
    }
    tx.execute(
        "UPDATE sync_staged_generations
         SET status = ?1, updated_at = ?2
         WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
        params![
            status,
            now,
            token.destination.provider,
            token.destination.account_id,
            token.destination.library_id.as_str(),
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Push the currently pinned staged generation to `provider` using exact pinned
/// bytes and independent file-backed blob pins:
/// - Always runs remote compatibility & writer-fork checks first so direct
///   resumes can never upload against an unsupported remote format or fork.
/// - Verifies local staging integrity (`manifest_bytes` + full object coverage).
/// - Abandons invalidated unpublished imports BEFORE uploading or retrying them.
/// - Observes `confirmation_status` before putting each object (including the
///   manifest!) so already-confirmed objects never trigger redundant retries.
pub fn upload_staged_to_provider<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
) -> DurablePublishResult<UploadOutcome> {
    let _ = check_remote_compatibility_and_forks(db, token, runtime_mode, provider)?;
    upload_staged_to_provider_inner(db, token, runtime_mode, provider)
}

fn upload_staged_to_provider_inner<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
) -> DurablePublishResult<UploadOutcome> {
    let (staged, manifest_bytes, objects) = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let active = verify_active_binding_on(&tx, token, runtime_mode)?;
        let active_mode = ProtectionMode::parse(&active.protection_mode)?;
        provider.validate_runtime_and_protection_mode(active_mode, runtime_mode)?;
        let Some(staged) = load_staged_generation_summary_on(&tx, &token.destination)? else {
            tx.commit()?;
            return Ok(UploadOutcome::NoStagedGeneration);
        };
        let manifest_bytes: Vec<u8> = tx.query_row(
            "SELECT manifest_bytes FROM sync_staged_generations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| r.get(0),
        )?;
        let objects = load_staged_objects_on(&tx, &token.destination)?;
        let _ = verify_staged_generation_integrity(
            &tx,
            &token.destination,
            runtime_mode,
            &staged,
            &manifest_bytes,
            &objects,
        )?;
        tx.commit()?;
        (staged, manifest_bytes, objects)
    };

    if is_staged_generation_invalidated(db, &staged, &objects, provider)? {
        abandon_staged_generation(
            db,
            token,
            runtime_mode,
            staged.writer_id,
            staged.generation,
        )?;
        return Ok(UploadOutcome::AbandonedInvalidated {
            abandoned_generation: staged.generation,
        });
    }

    let mut all_deps_ready = true;
    let mut failed_objects = 0usize;
    let mut remaining_unstaged = 0usize;

    // 1. Stage all missing or failed dependencies (blobs & chunks) first.
    for obj in objects.iter().filter(|o| o.object_kind != "manifest") {
        let expected_meta = ObjectMeta {
            byte_length: obj.byte_length,
            digest: obj.digest.clone(),
        };
        match provider.confirmation_status(&obj.object_key)? {
            ConfirmationStatus::Confirmed { meta } => {
                verify_meta_eq(&obj.object_key, &expected_meta, &meta)?;
                if obj.upload_state != "confirmed" {
                    update_staged_object_state(
                        db,
                        token,
                        runtime_mode,
                        StagedObjectUpdate {
                            expected_writer: staged.writer_id,
                            expected_generation: staged.generation,
                            object_key: &obj.object_key,
                            upload_state: "confirmed",
                            transfer_id: None,
                            last_error: None,
                        },
                    )?;
                }
                continue;
            }
            ConfirmationStatus::Staged { transfer_id, meta } => {
                verify_meta_eq(&obj.object_key, &expected_meta, &meta)?;
                if obj.upload_state != "staged" {
                    update_staged_object_state(
                        db,
                        token,
                        runtime_mode,
                        StagedObjectUpdate {
                            expected_writer: staged.writer_id,
                            expected_generation: staged.generation,
                            object_key: &obj.object_key,
                            upload_state: "staged",
                            transfer_id: Some(transfer_id),
                            last_error: None,
                        },
                    )?;
                }
                continue;
            }
            ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. } => {}
        }

        let put_res = match obj.object_kind.as_str() {
            "blob" => {
                let rel = obj.pinned_rel_path.as_deref().ok_or_else(|| {
                    DurablePublishError::CorruptState("staged blob missing pinned_rel_path".into())
                })?;
                validate_pinned_rel_path(rel)?;
                let abs_path = db.data_dir.join(rel);
                provider.put_immutable_file(&obj.object_key, &abs_path, &expected_meta)
            }
            "chunk" => {
                let bytes = obj.payload_bytes.as_deref().ok_or_else(|| {
                    DurablePublishError::CorruptState("staged chunk missing payload_bytes".into())
                })?;
                provider.put_immutable(&obj.object_key, bytes)
            }
            other => {
                return Err(DurablePublishError::CorruptState(format!(
                    "unexpected staged object_kind: {other}"
                )));
            }
        };

        match put_res {
            Ok(PutOutcome::Staged { transfer_id, meta })
            | Ok(PutOutcome::AlreadyStaged { transfer_id, meta }) => {
                verify_meta_eq(&obj.object_key, &expected_meta, &meta)?;
                update_staged_object_state(
                    db,
                    token,
                    runtime_mode,
                    StagedObjectUpdate {
                        expected_writer: staged.writer_id,
                        expected_generation: staged.generation,
                        object_key: &obj.object_key,
                        upload_state: "staged",
                        transfer_id: Some(transfer_id),
                        last_error: None,
                    },
                )?;
            }
            Ok(PutOutcome::AlreadyConfirmed { meta }) => {
                verify_meta_eq(&obj.object_key, &expected_meta, &meta)?;
                update_staged_object_state(
                    db,
                    token,
                    runtime_mode,
                    StagedObjectUpdate {
                        expected_writer: staged.writer_id,
                        expected_generation: staged.generation,
                        object_key: &obj.object_key,
                        upload_state: "confirmed",
                        transfer_id: None,
                        last_error: None,
                    },
                )?;
            }
            Err(ProviderError::Transient { reason, .. }) => {
                update_staged_object_state(
                    db,
                    token,
                    runtime_mode,
                    StagedObjectUpdate {
                        expected_writer: staged.writer_id,
                        expected_generation: staged.generation,
                        object_key: &obj.object_key,
                        upload_state: "failed",
                        transfer_id: None,
                        last_error: Some(&reason),
                    },
                )?;
                all_deps_ready = false;
                failed_objects += 1;
            }
            Err(ProviderError::OccupiedKeyConflict {
                key,
                existing,
                attempted,
            }) => {
                return Err(DurablePublishError::Publish(
                    PublishError::OccupiedObjectConflict {
                        key,
                        existing,
                        attempted,
                    },
                ));
            }
            Err(other) => return Err(DurablePublishError::Provider(other)),
        }
    }

    if !all_deps_ready {
        remaining_unstaged += 1;
        update_staged_generation_status(
            db,
            token,
            runtime_mode,
            staged.writer_id,
            staged.generation,
            "needs_retry",
        )?;
        return Ok(UploadOutcome::NeedsRetry {
            writer_id: staged.writer_id,
            generation: staged.generation,
            failed_objects,
            remaining_unstaged,
        });
    }

    // 2. All dependencies are staged/confirmed — observe manifest status first
    //    so an already-confirmed/staged manifest never issues a redundant put.
    let expected_manifest_meta = ObjectMeta {
        byte_length: staged.manifest_length,
        digest: staged.manifest_digest.clone(),
    };
    match provider.confirmation_status(&staged.manifest_key)? {
        ConfirmationStatus::Confirmed { meta } => {
            if meta != expected_manifest_meta {
                update_staged_generation_status(
                    db,
                    token,
                    runtime_mode,
                    staged.writer_id,
                    staged.generation,
                    "conflicted",
                )?;
                return Ok(UploadOutcome::GenerationConflict {
                    writer_id: staged.writer_id,
                    generation: staged.generation,
                    manifest_key: staged.manifest_key,
                });
            }
            update_staged_object_state(
                db,
                token,
                runtime_mode,
                StagedObjectUpdate {
                    expected_writer: staged.writer_id,
                    expected_generation: staged.generation,
                    object_key: &staged.manifest_key,
                    upload_state: "confirmed",
                    transfer_id: None,
                    last_error: None,
                },
            )?;
            update_staged_generation_status(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
                "staged",
            )?;
            return Ok(UploadOutcome::StagedAllDependenciesAndManifest {
                writer_id: staged.writer_id,
                generation: staged.generation,
                manifest_key: staged.manifest_key,
            });
        }
        ConfirmationStatus::Staged { transfer_id, meta } => {
            if meta != expected_manifest_meta {
                update_staged_generation_status(
                    db,
                    token,
                    runtime_mode,
                    staged.writer_id,
                    staged.generation,
                    "conflicted",
                )?;
                return Ok(UploadOutcome::GenerationConflict {
                    writer_id: staged.writer_id,
                    generation: staged.generation,
                    manifest_key: staged.manifest_key,
                });
            }
            update_staged_object_state(
                db,
                token,
                runtime_mode,
                StagedObjectUpdate {
                    expected_writer: staged.writer_id,
                    expected_generation: staged.generation,
                    object_key: &staged.manifest_key,
                    upload_state: "staged",
                    transfer_id: Some(transfer_id),
                    last_error: None,
                },
            )?;
            update_staged_generation_status(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
                "staged",
            )?;
            return Ok(UploadOutcome::StagedAllDependenciesAndManifest {
                writer_id: staged.writer_id,
                generation: staged.generation,
                manifest_key: staged.manifest_key,
            });
        }
        ConfirmationStatus::Missing | ConfirmationStatus::Failed { .. } => {}
    }

    // Record durable submission intent BEFORE invoking `put_immutable` on the
    // manifest so even a crash mid-request never leaves `upload_state =
    // 'not_started'` on a potentially submitted manifest.
    update_staged_object_state(
        db,
        token,
        runtime_mode,
        StagedObjectUpdate {
            expected_writer: staged.writer_id,
            expected_generation: staged.generation,
            object_key: &staged.manifest_key,
            upload_state: "staged",
            transfer_id: None,
            last_error: None,
        },
    )?;

    match provider.put_immutable(&staged.manifest_key, &manifest_bytes) {
        Ok(PutOutcome::Staged { transfer_id, meta })
        | Ok(PutOutcome::AlreadyStaged { transfer_id, meta }) => {
            verify_meta_eq(&staged.manifest_key, &expected_manifest_meta, &meta)?;
            update_staged_object_state(
                db,
                token,
                runtime_mode,
                StagedObjectUpdate {
                    expected_writer: staged.writer_id,
                    expected_generation: staged.generation,
                    object_key: &staged.manifest_key,
                    upload_state: "staged",
                    transfer_id: Some(transfer_id),
                    last_error: None,
                },
            )?;
            update_staged_generation_status(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
                "staged",
            )?;
            Ok(UploadOutcome::StagedAllDependenciesAndManifest {
                writer_id: staged.writer_id,
                generation: staged.generation,
                manifest_key: staged.manifest_key,
            })
        }
        Ok(PutOutcome::AlreadyConfirmed { meta }) => {
            verify_meta_eq(&staged.manifest_key, &expected_manifest_meta, &meta)?;
            update_staged_object_state(
                db,
                token,
                runtime_mode,
                StagedObjectUpdate {
                    expected_writer: staged.writer_id,
                    expected_generation: staged.generation,
                    object_key: &staged.manifest_key,
                    upload_state: "confirmed",
                    transfer_id: None,
                    last_error: None,
                },
            )?;
            update_staged_generation_status(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
                "staged",
            )?;
            Ok(UploadOutcome::StagedAllDependenciesAndManifest {
                writer_id: staged.writer_id,
                generation: staged.generation,
                manifest_key: staged.manifest_key,
            })
        }
        Err(ProviderError::Transient { reason, .. }) => {
            update_staged_object_state(
                db,
                token,
                runtime_mode,
                StagedObjectUpdate {
                    expected_writer: staged.writer_id,
                    expected_generation: staged.generation,
                    object_key: &staged.manifest_key,
                    upload_state: "failed",
                    transfer_id: None,
                    last_error: Some(&reason),
                },
            )?;
            update_staged_generation_status(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
                "needs_retry",
            )?;
            Ok(UploadOutcome::NeedsRetry {
                writer_id: staged.writer_id,
                generation: staged.generation,
                failed_objects: 1,
                remaining_unstaged: 0,
            })
        }
        Err(ProviderError::OccupiedKeyConflict { .. }) => {
            update_staged_object_state(
                db,
                token,
                runtime_mode,
                StagedObjectUpdate {
                    expected_writer: staged.writer_id,
                    expected_generation: staged.generation,
                    object_key: &staged.manifest_key,
                    upload_state: "failed",
                    transfer_id: None,
                    last_error: Some("competing remote manifest conflict"),
                },
            )?;
            update_staged_generation_status(
                db,
                token,
                runtime_mode,
                staged.writer_id,
                staged.generation,
                "conflicted",
            )?;
            Ok(UploadOutcome::GenerationConflict {
                writer_id: staged.writer_id,
                generation: staged.generation,
                manifest_key: staged.manifest_key,
            })
        }
        Err(other) => Err(DurablePublishError::Provider(other)),
    }
}

fn verify_meta_eq(
    key: &ObjectKey,
    expected: &ObjectMeta,
    actual: &ObjectMeta,
) -> DurablePublishResult<()> {
    if expected != actual {
        return Err(DurablePublishError::Publish(
            PublishError::ConfirmationMetadataMismatch {
                key: Box::new(key.clone()),
                expected: Box::new(expected.clone()),
                actual: Box::new(actual.clone()),
            },
        ));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Phase 4: Remote Confirmation Observation, Exact Acknowledgments & Callbacks
// -----------------------------------------------------------------------------

/// Observe remote confirmation status for EVERY object in the pinned staged
/// generation and commit exact acknowledgments ONLY once local staging
/// integrity is verified AND the manifest and every required new blob and chunk
/// are remotely confirmed with verified size and SHA-256 digest.
pub fn observe_and_confirm_staged<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    observed_account_id: Option<&str>,
) -> DurablePublishResult<ConfirmOutcome> {
    observe_and_confirm_staged_with_abort(
        db,
        token,
        runtime_mode,
        provider,
        observed_account_id,
        None,
    )
}

pub(crate) fn observe_and_confirm_staged_with_abort<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    observed_account_id: Option<&str>,
    abort_flag: Option<&AtomicBool>,
) -> DurablePublishResult<ConfirmOutcome> {
    check_not_aborted(abort_flag)?;
    if let Some(observed) = observed_account_id {
        if observed != token.destination.account_id {
            return Err(DurablePublishError::AccountMismatch {
                expected: token.destination.account_id.clone(),
                observed: Some(observed.to_string()),
            });
        }
    }

    let (staged, current_local_writer, manifest_bytes, state_fingerprint, objects) = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let Some(staged) = load_staged_generation_summary_on(&tx, &token.destination)? else {
            tx.commit()?;
            return Ok(ConfirmOutcome::NoStagedGeneration);
        };
        let local_writer = load_local_state_opt_on(&tx)?
            .ok_or_else(|| DurablePublishError::CorruptState("sync_local_state missing".into()))?
            .writer_id;
        let (manifest_bytes, state_fp_raw): (Vec<u8>, String) = tx.query_row(
            "SELECT manifest_bytes, state_fingerprint FROM sync_staged_generations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let state_fingerprint = Sha256Digest::parse_canonical(&state_fp_raw)?;
        let objects = load_staged_objects_on(&tx, &token.destination)?;
        let _ = verify_staged_generation_integrity(
            &tx,
            &token.destination,
            runtime_mode,
            &staged,
            &manifest_bytes,
            &objects,
        )?;
        tx.commit()?;
        (staged, local_writer, manifest_bytes, state_fingerprint, objects)
    };

    // If a restore/rotation advanced our local writer past `staged.writer_id`,
    // route observation through the exact prior-stage reconciler so confirmed
    // reviews/edits are credited once (and still-pending stages fail closed).
    if staged.writer_id != current_local_writer {
        return match reconcile_prior_writer_staged_generation(
            db,
            token,
            runtime_mode,
            provider,
            &staged,
            abort_flag,
        )? {
            PriorStageReconcileOutcome::None | PriorStageReconcileOutcome::Abandoned { .. } => {
                Ok(ConfirmOutcome::NoStagedGeneration)
            }
            PriorStageReconcileOutcome::CreditedConfirmed {
                writer_id,
                generation,
                manifest_key,
                manifest_digest,
                cleared_revisions,
                retained_newer_revisions,
            } => Ok(ConfirmOutcome::Confirmed {
                writer_id,
                generation,
                manifest_key,
                manifest_digest,
                cleared_revisions,
                retained_newer_revisions,
            }),
        };
    }

    if staged.status == "conflicted" {
        return Ok(ConfirmOutcome::GenerationConflict {
            writer_id: staged.writer_id,
            generation: staged.generation,
            manifest_key: staged.manifest_key,
        });
    }

    let mut observed_updates: Vec<(ObjectKey, &'static str, Option<u64>, Option<String>)> =
        Vec::with_capacity(objects.len());
    let mut confirmed_objects = 0usize;
    let mut failed_objects = 0usize;
    let mut unstaged_objects = 0usize;

    for obj in &objects {
        let expected_meta = ObjectMeta {
            byte_length: obj.byte_length,
            digest: obj.digest.clone(),
        };
        match provider.confirmation_status(&obj.object_key)? {
            ConfirmationStatus::Confirmed { meta } => {
                if meta != expected_meta {
                    if obj.object_kind == "manifest" {
                        update_staged_generation_status(
                            db,
                            token,
                            runtime_mode,
                            staged.writer_id,
                            staged.generation,
                            "conflicted",
                        )?;
                        return Ok(ConfirmOutcome::GenerationConflict {
                            writer_id: staged.writer_id,
                            generation: staged.generation,
                            manifest_key: staged.manifest_key,
                        });
                    }
                    return Err(DurablePublishError::Publish(
                        PublishError::ConfirmationMetadataMismatch {
                            key: Box::new(obj.object_key.clone()),
                            expected: Box::new(expected_meta),
                            actual: Box::new(meta),
                        },
                    ));
                }
                confirmed_objects += 1;
                observed_updates.push((obj.object_key.clone(), "confirmed", None, None));
            }
            ConfirmationStatus::Staged { transfer_id, meta } => {
                verify_meta_eq(&obj.object_key, &expected_meta, &meta)?;
                observed_updates.push((
                    obj.object_key.clone(),
                    "staged",
                    Some(transfer_id),
                    None,
                ));
            }
            ConfirmationStatus::Failed { reason, .. } => {
                if obj.object_kind == "manifest" {
                    if let Some(remote_meta) = provider.head(&obj.object_key)? {
                        if remote_meta != expected_meta {
                            update_staged_generation_status(
                                db,
                                token,
                                runtime_mode,
                                staged.writer_id,
                                staged.generation,
                                "conflicted",
                            )?;
                            return Ok(ConfirmOutcome::GenerationConflict {
                                writer_id: staged.writer_id,
                                generation: staged.generation,
                                manifest_key: staged.manifest_key,
                            });
                        }
                    }
                }
                failed_objects += 1;
                observed_updates.push((obj.object_key.clone(), "failed", None, Some(reason)));
            }
            ConfirmationStatus::Missing => {
                if obj.upload_state == "not_started" {
                    unstaged_objects += 1;
                } else {
                    failed_objects += 1;
                    if obj.upload_state != "failed" {
                        observed_updates.push((
                            obj.object_key.clone(),
                            "failed",
                            None,
                            Some("remote object missing after submission".to_string()),
                        ));
                    }
                }
            }
        }
    }

    let total_objects = objects.len();
    let now = chrono::Utc::now().timestamp_millis();

    if confirmed_objects < total_objects {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
        let Some(current) = load_staged_generation_summary_on(&tx, &token.destination)? else {
            return Ok(ConfirmOutcome::NoStagedGeneration);
        };
        if current.writer_id != staged.writer_id || current.generation != staged.generation {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "staged generation changed during confirmation observation".to_string(),
            });
        }
        for (key, state, tid, err) in &observed_updates {
            tx.execute(
                "UPDATE sync_staged_objects
                 SET upload_state = ?1, transfer_id = ?2, last_error = ?3, updated_at = ?4
                 WHERE provider = ?5 AND account_id = ?6 AND library_id = ?7 AND object_key = ?8",
                params![
                    state,
                    tid.map(|t| t as i64),
                    err.as_deref(),
                    now,
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    key.as_str(),
                ],
            )?;
        }
        let gen_status = if failed_objects > 0 || unstaged_objects > 0 {
            "needs_retry"
        } else {
            "staged"
        };
        tx.execute(
            "UPDATE sync_staged_generations SET status = ?1, updated_at = ?2
             WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
            params![
                gen_status,
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
        )?;
        tx.commit()?;

        if failed_objects > 0 || unstaged_objects > 0 {
            return Ok(ConfirmOutcome::NeedsRetry {
                writer_id: staged.writer_id,
                generation: staged.generation,
                failed_objects,
                unstaged_objects,
            });
        }
        return Ok(ConfirmOutcome::PendingConfirmation {
            writer_id: staged.writer_id,
            generation: staged.generation,
            confirmed_objects,
            total_objects,
        });
    }

    // EVERY required object (blobs, chunks, AND manifest) is remotely confirmed!
    // Recheck abort BEFORE taking the SQLite write lock so a shutdown/sign-out
    // after the final provider verification never clears dirty revisions or
    // deletes staged rows.
    check_not_aborted(abort_flag)?;
    // Re-verify integrity inside BEGIN IMMEDIATE and commit atomically.
    let (cleared_revisions, retained_newer_revisions, retired_pins) = {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        check_not_aborted(abort_flag)?;
        let active = verify_active_binding_on(&tx, token, runtime_mode)?;
        if let Some(observed) = observed_account_id {
            if observed != active.destination.account_id {
                return Err(DurablePublishError::AccountMismatch {
                    expected: active.destination.account_id,
                    observed: Some(observed.to_string()),
                });
            }
        }

        let Some(current) = load_staged_generation_summary_on(&tx, &token.destination)? else {
            return Ok(ConfirmOutcome::NoStagedGeneration);
        };
        if current.writer_id != staged.writer_id
            || current.generation != staged.generation
            || current.manifest_digest != staged.manifest_digest
            || current.manifest_length != staged.manifest_length
        {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "staged generation changed before confirmation commit".to_string(),
            });
        }
        // Lightweight identity check inside BEGIN IMMEDIATE (NO hashing under write lock!):
        // compare exact staged manifest_bytes and staged object keys/digests/lengths
        // against the snapshot already verified outside the write lock.
        let tx_manifest_bytes: Vec<u8> = tx.query_row(
            "SELECT manifest_bytes FROM sync_staged_generations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| r.get(0),
        )?;
        if tx_manifest_bytes != manifest_bytes {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "staged manifest bytes changed before confirmation commit".to_string(),
            });
        }
        let tx_obj_identities: Vec<(String, String, String, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT object_key, object_kind, digest, byte_length
                 FROM sync_staged_objects
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                 ORDER BY
                   CASE object_kind WHEN 'blob' THEN 0 WHEN 'chunk' THEN 1 ELSE 2 END ASC,
                   object_key ASC",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let expected_identities: Vec<(String, String, String, i64)> = objects
            .iter()
            .map(|o| {
                (
                    o.object_key.as_str(),
                    o.object_kind.clone(),
                    o.digest.as_prefixed_str(),
                    o.byte_length as i64,
                )
            })
            .collect();
        if tx_obj_identities != expected_identities {
            return Err(DurablePublishError::ConcurrentStateChange {
                detail: "staged objects changed before confirmation commit".to_string(),
            });
        }

        tx.execute(
            "INSERT INTO sync_destination_writers
               (provider, account_id, library_id, writer_id,
                last_allocated_generation, last_confirmed_generation,
                last_confirmed_manifest_key, last_confirmed_manifest_digest,
                last_confirmed_manifest_bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(provider, account_id, library_id, writer_id) DO UPDATE SET
               last_allocated_generation = MAX(last_allocated_generation, excluded.last_allocated_generation),
               last_confirmed_generation = excluded.last_confirmed_generation,
               last_confirmed_manifest_key = excluded.last_confirmed_manifest_key,
               last_confirmed_manifest_digest = excluded.last_confirmed_manifest_digest,
               last_confirmed_manifest_bytes = excluded.last_confirmed_manifest_bytes,
               updated_at = excluded.updated_at",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                staged.writer_id.to_string(),
                staged.generation as i64,
                staged.manifest_key.as_str(),
                staged.manifest_digest.as_prefixed_str(),
                manifest_bytes.as_slice(),
                now,
            ],
        )?;

        tx.execute(
            "INSERT INTO sync_writer_manifest_receipts
               (provider, account_id, library_id, writer_id, generation, manifest_key,
                manifest_digest, receipt_kind, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'self_confirmed', ?8)
             ON CONFLICT(provider, account_id, library_id, writer_id, generation) DO UPDATE SET
               manifest_key = excluded.manifest_key,
               manifest_digest = excluded.manifest_digest,
               receipt_kind = 'self_confirmed',
               recorded_at = excluded.recorded_at",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                staged.writer_id.to_string(),
                staged.generation as i64,
                staged.manifest_key.as_str(),
                staged.manifest_digest.as_prefixed_str(),
                now,
            ],
        )?;

        tx.execute(
            "UPDATE sync_destinations
             SET last_synced_state_digest = ?1, updated_at = ?2
             WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
            params![
                state_fingerprint.as_prefixed_str(),
                now,
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
        )?;

        let confirmed_blobs: Vec<(Sha256Digest, u64, ObjectKey)> = objects
            .iter()
            .filter(|o| o.object_kind == "blob")
            .map(|o| (o.digest.clone(), o.byte_length, o.object_key.clone()))
            .collect();
        record_remote_blobs_in_tx(&tx, &token.destination, &confirmed_blobs, now)?;

        let staged_revs = load_staged_revisions_on(&tx, &token.destination)?;
        let mut cleared = 0usize;
        let mut retained = 0usize;

        for StagedRevisionRow {
            domain,
            entity_id,
            secondary_id,
            field,
            writer_id: staged_writer,
            counter: staged_counter,
            revision_seq: staged_seq,
            included_review_delta: included_delta,
            ..
        } in staged_revs
        {
            let domain_str = domain_as_str(domain);
            let current_dirty: Option<(String, i64, i64, String, i64)> = tx
                .query_row(
                    "SELECT writer_id, counter, revision_seq, base_supersedes_json,
                            unpublished_review_delta
                     FROM sync_dirty_revisions
                     WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                    params![domain_str, entity_id, secondary_id, field],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;

            let Some((cur_w_raw, cur_c_i64, cur_seq_i64, cur_base_json, cur_delta_i64)) =
                current_dirty
            else {
                continue;
            };
            let cur_writer = WriterId::parse(&cur_w_raw)
                .map_err(|e| DurablePublishError::CorruptState(format!("dirty writer: {e}")))?;
            if cur_writer != staged_writer {
                retained += 1;
                continue;
            }
            let cur_counter = u64::try_from(cur_c_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative dirty counter".into()))?;
            let cur_seq = u64::try_from(cur_seq_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative dirty seq".into()))?;
            let cur_delta = u64::try_from(cur_delta_i64)
                .map_err(|_| DurablePublishError::CorruptState("negative dirty delta".into()))?;

            if domain == SyncDomain::VocabWords && field == "reviews" {
                let remaining = cur_delta.checked_sub(included_delta).ok_or_else(|| {
                    DurablePublishError::CorruptState(format!(
                        "vocab review delta underflow for {entity_id}: current={cur_delta}, included={included_delta}"
                    ))
                })?;
                if remaining == 0 {
                    tx.execute(
                        "DELETE FROM sync_dirty_revisions
                         WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                        params![domain_str, entity_id, secondary_id, field],
                    )?;
                    cleared += 1;
                } else {
                    tx.execute(
                        "UPDATE sync_dirty_revisions
                         SET unpublished_review_delta = ?1, updated_at = ?2
                         WHERE domain = ?3 AND entity_id = ?4 AND secondary_id = ?5 AND field = ?6",
                        params![
                            remaining as i64,
                            now,
                            domain_str,
                            entity_id,
                            secondary_id,
                            field,
                        ],
                    )?;
                    retained += 1;
                }
                continue;
            }

            if cur_counter == staged_counter && cur_seq == staged_seq {
                tx.execute(
                    "DELETE FROM sync_dirty_revisions
                     WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                    params![domain_str, entity_id, secondary_id, field],
                )?;
                cleared += 1;
            } else {
                if staged_counter > 0 && cur_counter > staged_counter {
                    let mut base: VersionVector = serde_json::from_str(&cur_base_json)
                        .map_err(|e| DurablePublishError::CorruptState(format!("base_supersedes: {e}")))?;
                    if staged_counter > base.get(&staged_writer) {
                        observe_version_in_vv(&mut base, staged_writer, staged_counter);
                        let updated_json = serde_json::to_string(&base).map_err(|e| {
                            DurablePublishError::CorruptState(format!("encode base_supersedes: {e}"))
                        })?;
                        tx.execute(
                            "UPDATE sync_dirty_revisions
                             SET base_supersedes_json = ?1, updated_at = ?2
                             WHERE domain = ?3 AND entity_id = ?4 AND secondary_id = ?5 AND field = ?6",
                            params![
                                updated_json,
                                now,
                                domain_str,
                                entity_id,
                                secondary_id,
                                field,
                            ],
                        )?;
                    }
                }
                retained += 1;
            }
        }

        let retired = delete_staged_rows_in_tx(&tx, &token.destination)?;
        check_not_aborted(abort_flag)?;
        tx.commit()?;
        (cleared, retained, retired)
    };

    remove_owned_pinned_files(&db.data_dir, &retired_pins);

    Ok(ConfirmOutcome::Confirmed {
        writer_id: staged.writer_id,
        generation: staged.generation,
        manifest_key: staged.manifest_key,
        manifest_digest: staged.manifest_digest,
        cleared_revisions,
        retained_newer_revisions,
    })
}

/// Process an asynchronous provider confirmation callback, failing closed if
/// the callback's destination, binding epoch, observed account, writer,
/// generation, or object key no longer matches the active staged publication.
pub fn deliver_confirmation_callback<P: SyncObjectProvider>(
    db: &Db,
    callback: &ConfirmationCallback,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
) -> DurablePublishResult<ConfirmOutcome> {
    if callback.observed_account_id != callback.token.destination.account_id {
        return Err(DurablePublishError::StaleCallback {
            reason: format!(
                "callback account {:?} does not match bound account {:?}",
                callback.observed_account_id, callback.token.destination.account_id
            ),
        });
    }

    {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_active_binding_on(&tx, &callback.token, runtime_mode).map_err(|e| match e {
            DurablePublishError::StaleBinding { reason } => {
                DurablePublishError::StaleCallback { reason }
            }
            DurablePublishError::DestinationPaused { status, reason } => {
                DurablePublishError::StaleCallback {
                    reason: format!("destination paused ({status:?}): {reason}"),
                }
            }
            other => other,
        })?;

        let Some(staged) = load_staged_generation_summary_on(&tx, &callback.token.destination)?
        else {
            return Err(DurablePublishError::StaleCallback {
                reason: "no active staged generation for callback".to_string(),
            });
        };
        if staged.writer_id != callback.writer_id || staged.generation != callback.generation {
            return Err(DurablePublishError::StaleCallback {
                reason: format!(
                    "callback targets ({}, gen {}), active staged is ({}, gen {})",
                    callback.writer_id, callback.generation, staged.writer_id, staged.generation
                ),
            });
        }
        let objects = load_staged_objects_on(&tx, &callback.token.destination)?;
        if !objects.iter().any(|o| o.object_key == callback.object_key) {
            return Err(DurablePublishError::StaleCallback {
                reason: format!(
                    "callback object {} is not part of staged generation {}",
                    callback.object_key, staged.generation
                ),
            });
        }
        tx.commit()?;
    }

    observe_and_confirm_staged(
        db,
        &callback.token,
        runtime_mode,
        provider,
        Some(&callback.observed_account_id),
    )
}

// -----------------------------------------------------------------------------
// High-Level Composed Publication Cycle
// -----------------------------------------------------------------------------

/// Run one end-to-end durable publication cycle:
/// 1. Check remote compatibility, reconcile any prior-writer staged generation,
///    and recover from any remote writer fork BEFORE comparing counters or
///    publishing.
/// 2. Stage a new pinned generation or resume an existing one (abandoning any
///    invalidated unpublished import without reusing its generation number).
/// 3. When resuming an existing stage, OBSERVE remote confirmation FIRST so
///    already-confirmed objects commit without redundant retries; only upload
///    missing/failed dependencies and manifest when needed.
/// 4. Observe remote confirmation status and commit exact acknowledgments once
///    every required object is confirmed.
pub fn publish_cycle<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
) -> DurablePublishResult<PublishCycleOutcome> {
    publish_cycle_with_remote_check(
        db,
        token,
        runtime_mode,
        provider,
        |db, token, runtime_mode, provider| {
            check_remote_compatibility_and_forks(db, token, runtime_mode, provider)
                .map(|rc| (rc, None))
        },
    )
}

/// Read-only check for whether the local replica has any staged work, dirty
/// revisions, or unsynced state that requires publishing to `token`.
fn has_pending_local_publication(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
) -> DurablePublishResult<bool> {
    let mut conn = db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    if load_staged_generation_summary_on(&tx, &token.destination)?.is_some() {
        tx.commit()?;
        return Ok(true);
    }
    if !list_dirty_revisions_on(&tx)?.is_empty() {
        tx.commit()?;
        return Ok(true);
    }
    let state = load_replica_state_on(&tx)?;
    let last_synced_raw: Option<String> = tx
        .query_row(
            "SELECT last_synced_state_digest FROM sync_destinations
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
    tx.commit()?;
    if replica_state_is_empty(&state) {
        return Ok(false);
    }
    let fp = compute_state_fingerprint(&state)?;
    let synced = last_synced_raw
        .as_deref()
        .and_then(|raw| Sha256Digest::parse_canonical(raw).ok())
        .is_some_and(|d| d == fp);
    Ok(!synced)
}

/// Composed publication cycle parameterized by `run_remote_check` so M3c can
/// route both initial and mid-publish (`GenerationConflict`) remote checks
/// through atomic receive+projection+download-queue commits AND guard unsafe
/// publication when any peer manifest had a transient read error.
pub(crate) fn publish_cycle_with_remote_check<P, E, F>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    run_remote_check: F,
) -> Result<PublishCycleOutcome, E>
where
    P: SyncObjectProvider,
    E: From<DurablePublishError>,
    F: FnMut(
        &Db,
        &BindingToken,
        PublicationRuntimeMode,
        &mut P,
    ) -> Result<(RemoteCheckOutcome, Option<ProviderError>), E>,
{
    publish_cycle_with_remote_check_and_abort(db, token, runtime_mode, provider, None, run_remote_check)
}

pub(crate) fn publish_cycle_with_remote_check_and_abort<P, E, F>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    abort_flag: Option<&AtomicBool>,
    mut run_remote_check: F,
) -> Result<PublishCycleOutcome, E>
where
    P: SyncObjectProvider,
    E: From<DurablePublishError>,
    F: FnMut(
        &Db,
        &BindingToken,
        PublicationRuntimeMode,
        &mut P,
    ) -> Result<(RemoteCheckOutcome, Option<ProviderError>), E>,
{
    check_not_aborted(abort_flag).map_err(E::from)?;
    let (mut remote_check, mut publish_guard_err) =
        run_remote_check(db, token, runtime_mode, provider)?;
    let mut total_pinned_blob_reads = 0usize;
    let mut abandoned_generations = Vec::new();

    for _ in 0..MAX_PUBLISH_CYCLE_ITERATIONS {
        check_not_aborted(abort_flag).map_err(E::from)?;
        if let Some(guard_err) = publish_guard_err.take() {
            if has_pending_local_publication(db, token, runtime_mode).map_err(E::from)? {
                return Err(E::from(DurablePublishError::Provider(guard_err)));
            }
            return Ok(PublishCycleOutcome::UpToDate { remote_check });
        }

        let stage = stage_or_resume_local_inner(db, token, runtime_mode, provider)
            .map_err(E::from)?;
        let (summary, resumed) = match stage {
            StageLocalOutcome::UpToDate => {
                return Ok(PublishCycleOutcome::UpToDate { remote_check });
            }
            StageLocalOutcome::ResumedExisting(s) => (s, true),
            StageLocalOutcome::StagedNew {
                summary,
                abandoned_invalidated_generation,
                pinned_blob_reads,
            } => {
                total_pinned_blob_reads += pinned_blob_reads;
                if let Some(abandoned) = abandoned_invalidated_generation {
                    abandoned_generations.push(abandoned);
                }
                (summary, false)
            }
        };

        // On resume, observe remote confirmation FIRST before retrying writes!
        if resumed {
            match observe_and_confirm_staged_with_abort(
                db,
                token,
                runtime_mode,
                provider,
                None,
                abort_flag,
            )
            .map_err(E::from)?
            {
                ConfirmOutcome::NoStagedGeneration => continue,
                ConfirmOutcome::GenerationConflict { .. } => {
                    let (rc, guard) = run_remote_check(db, token, runtime_mode, provider)?;
                    remote_check = rc;
                    publish_guard_err = guard;
                    continue;
                }
                ConfirmOutcome::PendingConfirmation {
                    writer_id,
                    generation,
                    confirmed_objects,
                    total_objects,
                } => {
                    return Ok(PublishCycleOutcome::StagedPendingConfirmation {
                        remote_check,
                        writer_id,
                        generation,
                        manifest_key: summary.manifest_key,
                        confirmed_objects,
                        total_objects,
                        pinned_blob_reads: total_pinned_blob_reads,
                        abandoned_generations,
                    });
                }
                ConfirmOutcome::Confirmed {
                    writer_id,
                    generation,
                    manifest_key,
                    manifest_digest,
                    cleared_revisions,
                    retained_newer_revisions,
                } => {
                    return Ok(PublishCycleOutcome::Confirmed {
                        remote_check,
                        writer_id,
                        generation,
                        manifest_key,
                        manifest_digest,
                        cleared_revisions,
                        retained_newer_revisions,
                        pinned_blob_reads: total_pinned_blob_reads,
                        abandoned_generations,
                    });
                }
                ConfirmOutcome::NeedsRetry { .. } => {}
            }
        }

        check_not_aborted(abort_flag).map_err(E::from)?;
        match upload_staged_to_provider_inner(db, token, runtime_mode, provider)
            .map_err(E::from)?
        {
            UploadOutcome::NoStagedGeneration => continue,
            UploadOutcome::AbandonedInvalidated {
                abandoned_generation,
            } => {
                abandoned_generations.push(abandoned_generation);
                continue;
            }
            UploadOutcome::GenerationConflict { .. } => {
                let (rc, guard) = run_remote_check(db, token, runtime_mode, provider)?;
                remote_check = rc;
                publish_guard_err = guard;
                continue;
            }
            UploadOutcome::NeedsRetry {
                writer_id,
                generation,
                failed_objects,
                ..
            } => {
                return Ok(PublishCycleOutcome::NeedsRetry {
                    remote_check,
                    writer_id,
                    generation,
                    failed_objects,
                    pinned_blob_reads: total_pinned_blob_reads,
                    abandoned_generations,
                });
            }
            UploadOutcome::StagedAllDependenciesAndManifest { .. } => {}
        }

        match observe_and_confirm_staged_with_abort(
            db,
            token,
            runtime_mode,
            provider,
            None,
            abort_flag,
        )
        .map_err(E::from)?
        {
            ConfirmOutcome::NoStagedGeneration => {
                return Ok(PublishCycleOutcome::UpToDate { remote_check });
            }
            ConfirmOutcome::GenerationConflict { .. } => {
                let (rc, guard) = run_remote_check(db, token, runtime_mode, provider)?;
                remote_check = rc;
                publish_guard_err = guard;
                continue;
            }
            ConfirmOutcome::PendingConfirmation {
                writer_id,
                generation,
                confirmed_objects,
                total_objects,
            } => {
                return Ok(PublishCycleOutcome::StagedPendingConfirmation {
                    remote_check,
                    writer_id,
                    generation,
                    manifest_key: summary.manifest_key,
                    confirmed_objects,
                    total_objects,
                    pinned_blob_reads: total_pinned_blob_reads,
                    abandoned_generations,
                });
            }
            ConfirmOutcome::NeedsRetry {
                writer_id,
                generation,
                failed_objects,
                ..
            } => {
                return Ok(PublishCycleOutcome::NeedsRetry {
                    remote_check,
                    writer_id,
                    generation,
                    failed_objects,
                    pinned_blob_reads: total_pinned_blob_reads,
                    abandoned_generations,
                });
            }
            ConfirmOutcome::Confirmed {
                writer_id,
                generation,
                manifest_key,
                manifest_digest,
                cleared_revisions,
                retained_newer_revisions,
            } => {
                return Ok(PublishCycleOutcome::Confirmed {
                    remote_check,
                    writer_id,
                    generation,
                    manifest_key,
                    manifest_digest,
                    cleared_revisions,
                    retained_newer_revisions,
                    pinned_blob_reads: total_pinned_blob_reads,
                    abandoned_generations,
                });
            }
        }
    }

    Err(E::from(DurablePublishError::CycleRetryLimitExceeded))
}
