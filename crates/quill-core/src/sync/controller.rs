//! Local-first Library Sync orchestration controller (#370 M5b).
//!
//! Owns:
//! - Backend activation guard (`MAC_REAL_ICLOUD_QUALIFIED = false` pending M6
//!   two-Mac signed qualification; Windows always excluded; isolated opt-in
//!   synthetic local directory substitution ONLY via non-default Cargo feature
//!   `sync-local-test-backend` on macOS dev builds with a validated sibling
//!   `com.wycstudios.quill-dev-sync-harness/harness.json`, never via env vars,
//!   URLs, renderer flags, or arbitrary paths).
//! - Local-only persisted upload consent in `secrets.db`, bound strictly to
//!   `(disclosure_id, device_uuid, provider, account_id, library_id)` and
//!   revoked on disconnect / rollback / local reset.
//! - Strictly read-only inspection (`ReadOnlyIcloudInspector` +
//!   `ReadOnlyIcloudProvider` + `IcloudLegacySource`) separated from upload
//!   permission (`IcloudProvider`).
//! - Opaque in-memory inspection and preview handles with cancellation and
//!   strict commit-time freshness + live-account + consent revalidation.
//! - Redacted, localized-key IPC snapshots (`LibrarySyncStatusSnapshot`,
//!   `CheckIcloudResult`, `SyncPreviewView`, `ConfirmSyncResult`, etc.) —
//!   never leaking filesystem paths, raw Apple tokens/emails, credentials,
//!   private library payloads, or internal OS errors.
//! - Non-blocking startup resume of confirmed destinations only, single-worker
//!   exclusivity, safe disconnect, recovery resume/rollback/cancel, and
//!   pre-reset worker/callback invalidation (`prepare_for_local_reset`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::host::ShellHost;
use crate::secrets::Secrets;
use crate::sync::capture::load_replica_state;
use crate::sync::device::DeviceIdentity;
use crate::sync::format::{
    LibraryId, ObjectKey, ProtectionMode, Sha256Digest, PROVIDER_MANAGED_DISCLOSURE_ID,
};
use crate::sync::icloud::{
    default_icloud_library_id, execute_scoped_legacy_reset, load_bound_account_token,
    resolve_icloud_container, resume_icloud_if_same_account, save_bound_account_token,
    scan_legacy_reset_inventory, verify_or_pause_exact_binding, AccountSwitchConfirmation,
    AccountVerification, DiscoveredLibrary, IcloudConsent, IcloudError, IcloudObserverHandle,
    IcloudProvider, IcloudProviderConfig, IcloudSystemBackend, LegacyResetError,
    LegacyResetExecutionOutcome, LegacyResetInventory, ListingResult, OpaqueAccountToken,
    ReadOnlyIcloudInspector, RequiredV2Presence, ResolvedIcloudContainer, UbiquitousItemState,
    DEFAULT_MIN_FREE_SPACE_BYTES, ICLOUD_PROVIDER_NAME,
};
use crate::sync::icloud_probe::DEFAULT_PROBE_TIMEOUT;
use crate::sync::identity::load_local_state_opt_on;
use crate::sync::merge::SyncDomain;
use crate::sync::publish::{
    disconnect_destination, load_active_destination, load_destination_writer,
    reconstruct_library_view_with_mode, BindingToken, ConfirmationStatus, DestinationKey,
    DestinationRecord, DestinationStatus, PublicationRuntimeMode, SyncObjectProvider,
};
use crate::sync::reconcile::{
    load_download_queue, retry_all_downloads, retry_download, AssetKind, DownloadStatus,
};
use crate::sync::recovery::inventory::inventory_local_library;
use crate::sync::recovery::planner::check_destination_isolation_on;
use crate::sync::recovery::{
    cancel_recovery_run, commit_recovery_with_account_switch, detect_local_evidence,
    load_recovery_runs, mark_pending_publication_cancelled_on_disconnect,
    precheck_rollback_eligibility, preview_recovery_with_account_switch, resume_recovery,
    resume_recovery_cancellable, rollback_recovery_run, validate_canonical_run_id, AccountIdentityObserver,
    AvailableSpaceProvider, CancellationToken, ConflictDecisionChoice, ConflictItem, ConflictKind,
    DefaultSpaceProvider, FixedSpaceProvider, LocalRecoveryEvidence, PreviewRequest,
    RecoveryBlocker, RecoveryConfirmation, RecoveryError, RecoveryPreview, RecoveryRunPhase,
    RecoveryRunRecord, RecoveryScenario, UnresolvedItem,
};
use crate::sync::worker::{
    AffectedIdsEventPayload, ShutdownOutcome, SyncWorker, SyncWorkerConfig, WorkerState,
    DEFAULT_SHUTDOWN_TIMEOUT, SYNC_LIBRARY_UPDATED_EVENT, SYNC_STATUS_CHANGED_EVENT,
};

/// Real macOS Apple iCloud activation stays locked in the backend pending M6
/// signed two-Mac qualification. Never controlled by URL, renderer flag,
/// environment variable, or arbitrary path.
pub const MAC_REAL_ICLOUD_QUALIFIED: bool = false;

const SECRET_CONSENT_PREFIX: &str = "sync:consent:";
const SECRET_ACCOUNT_TOKEN_PREFIX: &str = "sync:icloud:account_token:";
const SECRET_LEGACY_RESET_PREFIX: &str = "sync:legacy_reset:";
const MAX_CACHED_HANDLES: usize = 8;

/// Sanitized sync error helper: ALWAYS returns `"sync_error:<code>"` so no
/// internal path, token, or raw OS error crosses IPC.
pub fn sync_err(code: &str) -> AppError {
    AppError::Other(format!("sync_error:{code}"))
}

fn map_icloud_err_code(err: &IcloudError) -> &'static str {
    match err {
        IcloudError::RefusedInDev => "refused_in_dev",
        IcloudError::RefusedUnbundled => "refused_unbundled",
        IcloudError::UnsupportedPlatform => "unsupported_platform",
        IcloudError::ConsentRequired => "consent_required",
        IcloudError::DisclosureNotAcknowledged => "disclosure_not_acknowledged",
        IcloudError::MainThreadForbidden => "internal_error",
        IcloudError::ContainerUnavailable | IcloudError::ContainerTimedOut => {
            "container_unavailable"
        }
        IcloudError::AccountSignedOut => "account_signed_out",
        IcloudError::AccountMismatch => "account_mismatch",
        IcloudError::AccountSwitchConfirmationRequired => "account_switch_confirmation_required",
        IcloudError::QuotaExceeded => "quota_exceeded",
        IcloudError::Offline => "offline",
        IcloudError::LowDiskSpace => "low_disk_space",
        IcloudError::SymlinkRejected | IcloudError::PathAliasingRejected => "invalid_active_path",
        IcloudError::UnresolvedConflict => "verification_failed",
        IcloudError::PlaceholderPending => "placeholder_pending",
        IcloudError::CoordinatorFailed { .. } => "verification_failed",
        IcloudError::PermissionDenied => "permission_denied",
        IcloudError::Cancelled => "cancelled",
        IcloudError::AmbiguousSiblingLibraries => "ambiguous_sibling_libraries",
        IcloudError::RemoteLibraryMissing => "remote_library_missing",
        IcloudError::TokenArchiveError { .. } => "account_mismatch",
        IcloudError::Io { code } if code == "other_destination_has_unresolved_stage" => {
            "other_destination_has_unresolved_stage"
        }
        IcloudError::DurableState { code } if code == "other_destination_has_unresolved_stage" => {
            "other_destination_has_unresolved_stage"
        }
        IcloudError::DurableState { code } if code == "another_destination_active" => {
            "another_destination_active"
        }
        IcloudError::DurableState { code } if code == "worker_already_active" => {
            "worker_already_active"
        }
        IcloudError::Io { code } if code == "worker_already_active" => "worker_already_active",
        IcloudError::Io { .. } | IcloudError::InvalidKey { .. } | IcloudError::DurableState { .. } => {
            "sync_failed"
        }
    }
}

fn map_recovery_err_code(err: &RecoveryError) -> &'static str {
    match err {
        RecoveryError::Cancelled { .. } => "cancelled",
        RecoveryError::StalePreview { .. } => "stale_preview",
        RecoveryError::AccountChanged { observed: None, .. } => "account_signed_out",
        RecoveryError::AccountChanged { .. } => "account_mismatch",
        RecoveryError::LibraryMismatch { .. } => "library_mismatch",
        RecoveryError::InsufficientSpace { .. } => "low_disk_space",
        RecoveryError::Blocked { reasons } => {
            if reasons
                .iter()
                .any(|r| r.contains("SiblingLibrariesDetected") || r.contains("ambiguous_sibling"))
            {
                "ambiguous_sibling_libraries"
            } else {
                "blocked"
            }
        }
        RecoveryError::MissingDecision { .. } => "missing_decision",
        RecoveryError::InvalidDecision { .. } => "invalid_decision",
        RecoveryError::InvalidActivePath { .. } => "invalid_active_path",
        RecoveryError::UnresolvedOriginals { .. } => "unresolved_originals",
        RecoveryError::PublishNotApproved => "disclosure_not_acknowledged",
        RecoveryError::PublishForbiddenForLocalOnly => "publish_forbidden_for_local_only",
        RecoveryError::RollbackRejectedStale { .. } => "rollback_rejected_stale",
        RecoveryError::RollbackVerificationFailed { .. } => "rollback_verification_failed",
        RecoveryError::CrossDestinationHistoryConflict { .. } => {
            "cross_destination_history_blocked"
        }
        RecoveryError::ConsentRevoked { .. } => "consent_revoked",
        RecoveryError::RunNotFound { .. } => "run_not_found",
        RecoveryError::DurablePublish(
            crate::sync::publish::DurablePublishError::OtherDestinationHasUnresolvedStage { .. },
        ) => "other_destination_has_unresolved_stage",
        RecoveryError::DurablePublish(
            crate::sync::publish::DurablePublishError::AnotherDestinationActive { .. },
        ) => "another_destination_active",
        RecoveryError::Provider(p)
        | RecoveryError::Reconcile(crate::sync::reconcile::ReconcileError::Provider(p)) => {
            let s = p.to_string().to_ascii_lowercase();
            if s.contains("account_signed_out") {
                "account_signed_out"
            } else if s.contains("account_mismatch") {
                "account_mismatch"
            } else if s.contains("ambiguous_sibling_libraries") {
                "ambiguous_sibling_libraries"
            } else if s.contains("remote_library_missing") {
                "remote_library_missing"
            } else if s.contains("quota_exceeded") {
                "quota_exceeded"
            } else if s.contains("offline") {
                "offline"
            } else if s.contains("low_disk_space") {
                "low_disk_space"
            } else if s.contains("cancelled") {
                "cancelled"
            } else if s.contains("container_unavailable") {
                "container_unavailable"
            } else {
                "verification_failed"
            }
        }
        RecoveryError::CorruptState(s) if s.contains("remote_library_missing") => {
            "remote_library_missing"
        }
        RecoveryError::CorruptState(s) if s.contains("is no longer empty before initial publication") => {
            "destination_not_empty"
        }
        RecoveryError::CorruptState(s) if s.contains("incomplete_remote_state") => {
            "incomplete_remote_migration"
        }
        RecoveryError::CorruptState(s) if s.contains("incomplete_discovery") => {
            "incomplete_discovery"
        }
        _ => "recovery_failed",
    }
}

// -----------------------------------------------------------------------------
// Backend Enum (macOS production / isolated QA synthetic / unit-test injected)
// -----------------------------------------------------------------------------

#[derive(Clone)]
pub enum SyncBackend {
    Unsupported,
    #[cfg(target_os = "macos")]
    MacOs(Arc<crate::sync::icloud::native_macos::MacOsIcloudBackend>),
    #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
    SyntheticQa(Arc<crate::sync::test_harness::SyntheticQaIcloudBackend>),
    #[cfg(test)]
    Injected(Arc<crate::sync::icloud::simulated_backend::InjectedIcloudBackend>),
}

impl SyncBackend {
    fn is_supported(&self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    fn resolve_is_dev(&self, core_is_dev: bool, _test_is_dev_override: Option<bool>) -> bool {
        match self {
            #[cfg(test)]
            Self::Injected(_) => _test_is_dev_override.unwrap_or(false),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(_) => core_is_dev,
            #[cfg(target_os = "macos")]
            Self::MacOs(_) => core_is_dev,
            Self::Unsupported => core_is_dev,
        }
    }
}

#[allow(unused_variables)]
impl IcloudSystemBackend for SyncBackend {
    fn is_native_production_backend(&self) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.is_native_production_backend(),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.is_native_production_backend(),
            #[cfg(test)]
            Self::Injected(b) => b.is_native_production_backend(),
            Self::Unsupported => false,
        }
    }

    fn resolve_container_root(
        &self,
        is_dev: bool,
        consent: &IcloudConsent,
        timeout: Duration,
    ) -> Result<PathBuf, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.resolve_container_root(is_dev, consent, timeout),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.resolve_container_root(is_dev, consent, timeout),
            #[cfg(test)]
            Self::Injected(b) => b.resolve_container_root(is_dev, consent, timeout),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn current_account_token(&self) -> Result<Option<Arc<dyn OpaqueAccountToken>>, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.current_account_token(),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.current_account_token(),
            #[cfg(test)]
            Self::Injected(b) => b.current_account_token(),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn unarchive_account_token(
        &self,
        archived_bytes: &[u8],
    ) -> Result<Arc<dyn OpaqueAccountToken>, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.unarchive_account_token(archived_bytes),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.unarchive_account_token(archived_bytes),
            #[cfg(test)]
            Self::Injected(b) => b.unarchive_account_token(archived_bytes),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn item_state(&self, path: &Path) -> Result<UbiquitousItemState, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.item_state(path),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.item_state(path),
            #[cfg(test)]
            Self::Injected(b) => b.item_state(path),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn start_downloading(&self, path: &Path) -> Result<(), IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.start_downloading(path),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.start_downloading(path),
            #[cfg(test)]
            Self::Injected(b) => b.start_downloading(path),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn coordinate_read(
        &self,
        path: &Path,
        without_changes: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.coordinate_read(path, without_changes, accessor),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.coordinate_read(path, without_changes, accessor),
            #[cfg(test)]
            Self::Injected(b) => b.coordinate_read(path, without_changes, accessor),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn coordinate_write(
        &self,
        path: &Path,
        for_deleting: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.coordinate_write(path, for_deleting, accessor),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.coordinate_write(path, for_deleting, accessor),
            #[cfg(test)]
            Self::Injected(b) => b.coordinate_write(path, for_deleting, accessor),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn list_tree(
        &self,
        container_root: &Path,
        dir_path: &Path,
    ) -> Result<ListingResult, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.list_tree(container_root, dir_path),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.list_tree(container_root, dir_path),
            #[cfg(test)]
            Self::Injected(b) => b.list_tree(container_root, dir_path),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn available_disk_bytes(&self, path: &Path) -> Result<Option<u64>, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.available_disk_bytes(path),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.available_disk_bytes(path),
            #[cfg(test)]
            Self::Injected(b) => b.available_disk_bytes(path),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn start_observers(
        &self,
        container_root: &Path,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.start_observers(container_root, on_account_change, on_remote_change),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => {
                b.start_observers(container_root, on_account_change, on_remote_change)
            }
            #[cfg(test)]
            Self::Injected(b) => {
                b.start_observers(container_root, on_account_change, on_remote_change)
            }
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }

    fn ensure_metadata_gathered(
        &self,
        container_root: &Path,
        cancel: &AtomicBool,
        timeout: Duration,
    ) -> Result<(), IcloudError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOs(b) => b.ensure_metadata_gathered(container_root, cancel, timeout),
            #[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
            Self::SyntheticQa(b) => b.ensure_metadata_gathered(container_root, cancel, timeout),
            #[cfg(test)]
            Self::Injected(b) => b.ensure_metadata_gathered(container_root, cancel, timeout),
            Self::Unsupported => Err(IcloudError::UnsupportedPlatform),
        }
    }
}

// -----------------------------------------------------------------------------
// Live Account Observer (verifies native `token_equals` on every commit step)
// -----------------------------------------------------------------------------

struct LiveIcloudAccountObserver {
    backend: Arc<SyncBackend>,
    expected_token: Arc<dyn OpaqueAccountToken>,
    expected_opaque_account_id: String,
}

impl AccountIdentityObserver for LiveIcloudAccountObserver {
    fn current_account_id(&self, _provider: &str) -> crate::sync::recovery::RecoveryResult<Option<String>> {
        match self.backend.current_account_token() {
            Ok(Some(live)) if live.token_equals(self.expected_token.as_ref()) => {
                Ok(Some(self.expected_opaque_account_id.clone()))
            }
            Ok(Some(_)) => Ok(Some("icloud-unmatched-account".to_string())),
            Ok(None) => Ok(None),
            Err(err) => Err(RecoveryError::CorruptState(err.category_code().to_string())),
        }
    }
}

// -----------------------------------------------------------------------------
// Local-Only Persisted Consent Bound to (Disclosure, Device, Account, Library)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSyncConsent {
    pub disclosure_id: String,
    pub device_uuid: String,
    pub provider: String,
    pub account_id: String,
    pub library_id: String,
    pub acknowledged_at: i64,
}

fn consent_secret_key(dest: &DestinationKey) -> String {
    format!(
        "{SECRET_CONSENT_PREFIX}{}:{}:{}",
        dest.provider,
        dest.account_id,
        dest.library_id.as_str()
    )
}

pub fn save_persisted_sync_consent(
    secrets: &Secrets,
    device_uuid: &str,
    dest: &DestinationKey,
    disclosure_id: &str,
    now_ms: i64,
) -> Result<(), IcloudError> {
    if disclosure_id != PROVIDER_MANAGED_DISCLOSURE_ID {
        return Err(IcloudError::DisclosureNotAcknowledged);
    }
    let record = PersistedSyncConsent {
        disclosure_id: disclosure_id.to_string(),
        device_uuid: device_uuid.to_string(),
        provider: dest.provider.clone(),
        account_id: dest.account_id.clone(),
        library_id: dest.library_id.as_str().to_string(),
        acknowledged_at: now_ms,
    };
    let json = serde_json::to_string(&record).map_err(|_| IcloudError::DurableState {
        code: "consent_serialize_failed".to_string(),
    })?;
    secrets
        .set(&consent_secret_key(dest), &json)
        .map_err(|_| IcloudError::DurableState {
            code: "consent_write_failed".to_string(),
        })
}

pub fn load_persisted_sync_consent(
    secrets: &Secrets,
    dest: &DestinationKey,
) -> Option<PersistedSyncConsent> {
    let raw = secrets.get(&consent_secret_key(dest))?;
    serde_json::from_str(&raw).ok()
}

pub fn verify_persisted_sync_consent(
    secrets: &Secrets,
    device_uuid: &str,
    dest: &DestinationKey,
) -> Result<IcloudConsent, IcloudError> {
    let Some(record) = load_persisted_sync_consent(secrets, dest) else {
        return Err(IcloudError::DisclosureNotAcknowledged);
    };
    if record.disclosure_id != PROVIDER_MANAGED_DISCLOSURE_ID
        || record.device_uuid != device_uuid
        || record.provider != dest.provider
        || record.account_id != dest.account_id
        || record.library_id != dest.library_id.as_str()
    {
        return Err(IcloudError::DisclosureNotAcknowledged);
    }
    IcloudConsent::for_provider_managed_sync(&record.disclosure_id)
}

pub fn delete_persisted_sync_consent(secrets: &Secrets, dest: &DestinationKey) -> AppResult<()> {
    let key = consent_secret_key(dest);
    let conn = secrets
        .conn
        .lock()
        .map_err(|_| sync_err("secrets_lock_failed"))?;
    conn.execute("DELETE FROM secrets WHERE key = ?1", params![key])
        .map_err(|_| sync_err("secrets_write_failed"))?;
    Ok(())
}

fn delete_account_token_secret(secrets: &Secrets, account_id: &str) {
    let key = format!("{SECRET_ACCOUNT_TOKEN_PREFIX}{account_id}");
    if let Ok(conn) = secrets.conn.lock() {
        let _ = conn.execute("DELETE FROM secrets WHERE key = ?1", params![key]);
    }
}

/// Strictly local originating-Mac provenance and state for post-fresh-start
/// earlier-library reset (#395). Persisted in `secrets.db` (never synced to
/// iCloud) and bound to `(device_uuid, provider, account_id, library_id, origin_run_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedLegacyResetOrigin {
    pub device_uuid: String,
    pub provider: String,
    pub account_id: String,
    pub library_id: String,
    pub origin_run_id: String,
    /// `"verifying_upload"` | `"available"` | `"changed"` | `"incomplete"` | `"completed"` | `"dismissed"` | `"revoked"`
    pub status: String,
    pub total_files: usize,
    pub book_files: usize,
    pub cover_files: usize,
    pub record_files: usize,
    pub unreadable_files: usize,
    pub deleted_files: usize,
    pub remaining_files: usize,
    #[serde(default)]
    pub remaining_directories: usize,
    pub error_code: Option<String>,
    pub updated_at: i64,
}

impl PersistedLegacyResetOrigin {
    fn is_terminal_hidden(&self) -> bool {
        matches!(self.status.as_str(), "dismissed" | "revoked")
    }
}

fn legacy_reset_secret_key(dest: &DestinationKey) -> String {
    format!(
        "{SECRET_LEGACY_RESET_PREFIX}{}:{}:{}",
        dest.provider,
        dest.account_id,
        dest.library_id.as_str()
    )
}

fn save_persisted_legacy_reset_origin(
    secrets: &Secrets,
    dest: &DestinationKey,
    record: &PersistedLegacyResetOrigin,
) -> AppResult<()> {
    let json = serde_json::to_string(record).map_err(|_| sync_err("secrets_write_failed"))?;
    secrets
        .set(&legacy_reset_secret_key(dest), &json)
        .map_err(|_| sync_err("secrets_write_failed"))
}

fn load_verified_legacy_reset_origin(
    secrets: &Secrets,
    device_uuid: &str,
    dest: &DestinationKey,
) -> Option<PersistedLegacyResetOrigin> {
    let raw = secrets.get(&legacy_reset_secret_key(dest))?;
    let record: PersistedLegacyResetOrigin = serde_json::from_str(&raw).ok()?;
    if record.device_uuid != device_uuid
        || record.provider != dest.provider
        || record.account_id != dest.account_id
        || record.library_id != dest.library_id.as_str()
    {
        return None;
    }
    Some(record)
}

fn revoke_persisted_legacy_reset_origin(
    secrets: &Secrets,
    device_uuid: &str,
    dest: &DestinationKey,
) -> AppResult<()> {
    let record = PersistedLegacyResetOrigin {
        device_uuid: device_uuid.to_string(),
        provider: dest.provider.clone(),
        account_id: dest.account_id.clone(),
        library_id: dest.library_id.as_str().to_string(),
        origin_run_id: String::new(),
        status: "revoked".to_string(),
        total_files: 0,
        book_files: 0,
        cover_files: 0,
        record_files: 0,
        unreadable_files: 0,
        deleted_files: 0,
        remaining_files: 0,
        remaining_directories: 0,
        error_code: None,
        updated_at: chrono::Utc::now().timestamp_millis(),
    };
    save_persisted_legacy_reset_origin(secrets, dest, &record)
}

/// Strictly redacted broadcast signal emitted on `sync:status-changed`.
/// Contains ZERO book titles, paths, library/account IDs, tokens, or raw errors.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RedactedStatusChangedSignal {
    controls_enabled: bool,
    state: String,
    has_error: bool,
    pending_uploads: usize,
    pending_downloads: usize,
    last_verified_sync_at: Option<i64>,
}

// -----------------------------------------------------------------------------
// Redacted IPC DTOs (zero paths, zero raw tokens/emails, zero library IDs/codes)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySyncStatusSnapshot {
    pub platform_supported: bool,
    pub controls_enabled: bool,
    pub disabled_reason: Option<String>,
    pub state: String,
    pub connected_library: Option<ConnectedLibrarySummary>,
    pub paused_account_info: Option<PausedAccountSummary>,
    pub recovery: LocalRecoverySummary,
    #[serde(default)]
    pub legacy_reset: Option<LegacyResetSummary>,
    pub error_code: Option<String>,
    pub disclosure_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyResetSummary {
    /// `"verifying_upload"` | `"available"` | `"changed"` | `"deleting"` | `"incomplete"` | `"completed"`
    pub status: String,
    pub uploaded_books: usize,
    pub total_books: usize,
    pub total_files: usize,
    pub book_files: usize,
    pub cover_files: usize,
    pub record_files: usize,
    pub unreadable_files: usize,
    pub deleted_files: usize,
    pub remaining_files: usize,
    #[serde(default)]
    pub remaining_directories: usize,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyResetPreviewView {
    pub reset_handle: String,
    pub total_files: usize,
    pub book_files: usize,
    pub cover_files: usize,
    pub record_files: usize,
    pub unreadable_files: usize,
    pub legacy_dir_count: usize,
    pub local_books_count: usize,
    pub already_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyResetConfirmResult {
    /// `"completed"` | `"changed"` | `"incomplete"`
    pub status: String,
    pub total_files: usize,
    pub deleted_files: usize,
    pub remaining_files: usize,
    pub local_books_count: usize,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedLibrarySummary {
    pub last_verified_sync_at: Option<i64>,
    pub pending_uploads: usize,
    pub pending_downloads: usize,
    pub pending_cover_downloads: usize,
    pub failed_downloads: Vec<FailedBookDownloadItem>,
    pub total_books: usize,
    pub available_offline_books: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedBookDownloadItem {
    pub book_id: String,
    pub title: String,
    pub error_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PausedAccountSummary {
    pub pending_upload_count: usize,
    pub has_unresolved_stage: bool,
    pub reason: String,
    pub requires_fresh_setup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRecoverySummary {
    pub needs_attention: bool,
    pub missing_book_count: usize,
    pub invalid_book_count: usize,
    pub total_local_books: usize,
    pub readable_local_books: usize,
    pub has_legacy_evidence: bool,
    pub incomplete_run: Option<IncompleteRecoveryRunSummary>,
    pub last_completed_recovery: Option<CompletedRecoverySummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncompleteRecoveryRunSummary {
    pub run_id: String,
    pub scenario: String,
    pub phase: String,
    pub can_resume: bool,
    pub can_rollback: bool,
    pub can_cancel: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedRecoverySummary {
    pub run_id: String,
    pub scenario: String,
    pub has_verified_backup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckIcloudResult {
    /// `"preview_ready"` | `"choose_recovery_mode"` | `"multiple_libraries"` |
    /// `"same_account_resumable"` | `"reapproval_required"` |
    /// `"account_switch_confirmation_needed"`
    pub outcome: String,
    pub inspection_handle: String,
    pub has_legacy_files: bool,
    pub legacy_book_count: usize,
    pub missing_local_book_count: usize,
    #[serde(default)]
    pub can_start_fresh: bool,
    pub preview: Option<SyncPreviewView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPreviewView {
    pub preview_handle: String,
    pub scenario: String,
    pub requires_upload_consent: bool,
    pub disclosure_id: Option<String>,
    pub counts: PreviewCountsView,
    pub can_commit: bool,
    pub already_migrated_repeat_join: bool,
    pub will_publish_new_baseline: bool,
    pub missing_originals: Vec<MissingOriginalItem>,
    pub conflicts: Vec<PreviewConflictItem>,
    pub blockers: Vec<PreviewBlockerItem>,
    pub subsequent_legacy_writes_count: usize,
    pub account_switch_notice: bool,
    pub has_retryable_evicted_items: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewCountsView {
    pub total_books_after: usize,
    pub local_books: usize,
    pub readable_local_books: usize,
    pub remote_or_source_books: usize,
    pub to_upload: usize,
    pub to_download: usize,
    pub in_both: usize,
    pub missing_local_books: usize,
    pub unavailable_originals: usize,
    pub conflicts_requiring_decision: usize,
    pub stale_deleted_books_suppressed: usize,
    pub proven_local_unpublished_edits: usize,
    #[serde(default)]
    pub local_highlights: usize,
    #[serde(default)]
    pub local_notes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingOriginalItem {
    pub book_id: String,
    pub title: String,
    pub author: Option<String>,
    /// `"waiting"` | `"missing"` | `"unavailable"`
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewConflictItem {
    pub conflict_id: String,
    pub kind: String,
    pub domain: String,
    pub entity_id: String,
    pub book_title: Option<String>,
    pub book_author: Option<String>,
    pub item_label: Option<String>,
    pub field: Option<String>,
    pub local_summary: String,
    pub remote_summary: String,
    /// Structured semantic kind for localized UI formatting without mangling
    /// literal user strings (e.g., a book literally titled `"None"`):
    /// `"literal"` | `"empty"` | `"reading_state"` | `"kept_with_local_edits"` |
    /// `"deleted_in_icloud"` | `"anchor_mismatch"` | `"vocab_schedule"` |
    /// `"pinned"` | `"unpinned"`.
    pub local_value_kind: Option<String>,
    pub remote_value_kind: Option<String>,
    pub local_status: Option<String>,
    pub remote_status: Option<String>,
    pub local_progress: Option<u8>,
    pub remote_progress: Option<u8>,
    pub requires_decision: bool,
    pub allowed_choices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewBlockerItem {
    pub code: String,
    pub affected_items: Vec<String>,
    pub candidate_ids: Vec<String>,
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmSyncResult {
    pub run_id: String,
    pub scenario: String,
    pub phase: String,
    pub books_copied_locally: usize,
    pub total_local_books: usize,
    pub awaiting_remote_confirmation: bool,
    pub has_verified_backup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryActionResult {
    pub run_id: String,
    pub previous_phase: Option<String>,
    pub final_phase: String,
    pub restored_from_rollback: bool,
    pub restored_file_count: usize,
    pub removed_new_file_count: usize,
    pub total_local_books: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalResetPrepReport {
    pub worker_stopped: bool,
    pub destinations_detached: usize,
    pub consent_cleared: bool,
    pub preview_handles_invalidated: usize,
}

// -----------------------------------------------------------------------------
// In-Memory Opaque Handles
// -----------------------------------------------------------------------------

struct StoredInspection {
    observed_token: Arc<dyn OpaqueAccountToken>,
    opaque_account_id: String,
    v2_libraries: Vec<DiscoveredLibrary>,
    has_legacy_files: bool,
    account_switch_from: Option<DestinationKey>,
}

struct StoredPreview {
    request: PreviewRequest,
    preview_fingerprint: Sha256Digest,
    observed_token: Arc<dyn OpaqueAccountToken>,
    account_switch_from: Option<DestinationKey>,
    allowed_decisions: BTreeMap<String, Vec<ConflictDecisionChoice>>,
    uses_legacy_source: bool,
    audit_legacy_source: bool,
    discovered_v2_library_ids: BTreeSet<String>,
    discovered_has_legacy_files: bool,
    fresh_start_legacy_fingerprint: Option<Sha256Digest>,
    blocked_unverified_existing_v2: bool,
}

struct StoredLegacyResetPreview {
    destination: DestinationKey,
    binding_epoch: u64,
    worker_session_gen: Option<u64>,
    origin_run_id: String,
    observed_token: Arc<dyn OpaqueAccountToken>,
    inventory: LegacyResetInventory,
}

struct LegacyResetInProgressGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for LegacyResetInProgressGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
struct ActiveControllerOp {
    id: u64,
    cancel_flag: Arc<AtomicBool>,
    cancel_token: CancellationToken,
}

#[derive(Default)]
struct OpSyncState {
    generation: u64,
    next_op_id: u64,
    active: Option<ActiveControllerOp>,
    teardown_in_progress: bool,
}

#[derive(Default)]
struct PendingPubFollowupState {
    generation: u64,
    running: bool,
    target: Option<DestinationKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalizationOutcome {
    Completed,
    StillPending,
    PausedNeedsUser,
}

struct ExclusiveOpGuard {
    op_sync: Arc<(Mutex<OpSyncState>, Condvar)>,
    op_id: u64,
    generation: u64,
    cancel_flag: Arc<AtomicBool>,
    cancel_token: CancellationToken,
}

impl ExclusiveOpGuard {
    fn is_cancelled(&self) -> bool {
        if self.cancel_flag.load(Ordering::Acquire) || self.cancel_token.is_cancelled() {
            return true;
        }
        let guard = self.op_sync.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.generation != self.generation || guard.teardown_in_progress
    }
}

impl Drop for ExclusiveOpGuard {
    fn drop(&mut self) {
        let mut guard = self.op_sync.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active.as_ref().is_some_and(|a| a.id == self.op_id) {
            guard.active = None;
            self.op_sync.1.notify_all();
        }
    }
}

/// Reserves teardown ownership in `OpSyncState` from before draining in-flight
/// operations until disconnect / local-reset preparation finishes (or unwinds),
/// blocking any concurrent check/preview/confirm/retry/resume from acquiring
/// the slot or inserting fresh handles during teardown.
struct TeardownGuard {
    op_sync: Arc<(Mutex<OpSyncState>, Condvar)>,
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        let mut guard = self.op_sync.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.teardown_in_progress = false;
        self.op_sync.1.notify_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryActionKind {
    Resume,
    Rollback,
    Cancel,
}

const EVIDENCE_CACHE_TTL: Duration = Duration::from_secs(15);

// -----------------------------------------------------------------------------
// LibrarySyncController
// -----------------------------------------------------------------------------

pub struct LibrarySyncController {
    local_dir: PathBuf,
    is_dev: bool,
    db: Db,
    secrets: Arc<Secrets>,
    device: DeviceIdentity,
    host: Arc<dyn ShellHost>,
    sync_worker: Arc<SyncWorker>,
    backend: Mutex<SyncBackend>,
    #[cfg(test)]
    test_is_dev_override: Mutex<Option<bool>>,
    #[cfg(test)]
    test_space_override: Mutex<Option<u64>>,
    #[cfg(test)]
    test_worker_config: Mutex<Option<SyncWorkerConfig>>,
    op_sync: Arc<(Mutex<OpSyncState>, Condvar)>,
    pending_pub_followup: Arc<(Mutex<PendingPubFollowupState>, Condvar)>,
    pending_pub_siblings: Mutex<Vec<String>>,
    pending_pub_pause_error: Mutex<Option<String>>,
    inspections: Mutex<HashMap<String, StoredInspection>>,
    previews: Mutex<HashMap<String, StoredPreview>>,
    legacy_reset_previews: Mutex<HashMap<String, StoredLegacyResetPreview>>,
    legacy_reset_verification_blocked: Mutex<Option<DestinationKey>>,
    active_resolved_container: Mutex<Option<(DestinationKey, ResolvedIcloudContainer)>>,
    legacy_reset_in_progress: Arc<AtomicBool>,
    cached_evidence: Mutex<Option<(Instant, Option<SystemTime>, LocalRecoveryEvidence)>>,
    startup_error_code: Mutex<Option<String>>,
    boot_resume_started: AtomicBool,
    shutting_down: AtomicBool,
}

impl LibrarySyncController {
    pub fn new(
        local_dir: PathBuf,
        is_dev: bool,
        db: Db,
        secrets: Arc<Secrets>,
        device: DeviceIdentity,
        host: Arc<dyn ShellHost>,
        sync_worker: Arc<SyncWorker>,
    ) -> Arc<Self> {
        let initial_backend = Self::select_default_backend(&local_dir, is_dev);
        let ctrl = Arc::new(Self {
            local_dir,
            is_dev,
            db,
            secrets,
            device,
            host,
            sync_worker: Arc::clone(&sync_worker),
            backend: Mutex::new(initial_backend),
            #[cfg(test)]
            test_is_dev_override: Mutex::new(None),
            #[cfg(test)]
            test_space_override: Mutex::new(None),
            #[cfg(test)]
            test_worker_config: Mutex::new(None),
            op_sync: Arc::new((Mutex::new(OpSyncState::default()), Condvar::new())),
            pending_pub_followup: Arc::new((
                Mutex::new(PendingPubFollowupState::default()),
                Condvar::new(),
            )),
            pending_pub_siblings: Mutex::new(Vec::new()),
            pending_pub_pause_error: Mutex::new(None),
            inspections: Mutex::new(HashMap::new()),
            previews: Mutex::new(HashMap::new()),
            legacy_reset_previews: Mutex::new(HashMap::new()),
            legacy_reset_verification_blocked: Mutex::new(None),
            active_resolved_container: Mutex::new(None),
            legacy_reset_in_progress: Arc::new(AtomicBool::new(false)),
            cached_evidence: Mutex::new(None),
            startup_error_code: Mutex::new(None),
            boot_resume_started: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
        });
        let weak_ctrl: Weak<Self> = Arc::downgrade(&ctrl);
        sync_worker.set_on_verified_pass(Some(Arc::new(move |dest, stop_flag| {
            if let Some(c) = weak_ctrl.upgrade() {
                c.on_worker_verified_pass(dest, stop_flag);
            }
        })));
        ctrl
    }

    #[allow(unused_variables)]
    fn select_default_backend(local_dir: &Path, is_dev: bool) -> SyncBackend {
        #[cfg(not(target_os = "macos"))]
        {
            SyncBackend::Unsupported
        }
        #[cfg(target_os = "macos")]
        {
            #[cfg(feature = "macos-sync-test-app")]
            {
                if !is_dev
                    && crate::paths::is_valid_sync_test_data_dir(local_dir)
                    && crate::sync::icloud::native_macos::is_signed_and_entitled_mac_app()
                {
                    return SyncBackend::MacOs(Arc::new(
                        crate::sync::icloud::native_macos::MacOsIcloudBackend::new(),
                    ));
                }
                SyncBackend::Unsupported
            }
            #[cfg(feature = "macos-nightly-icloud")]
            {
                if !is_dev
                    && crate::sync::icloud::native_macos::is_signed_and_entitled_mac_app()
                {
                    return SyncBackend::MacOs(Arc::new(
                        crate::sync::icloud::native_macos::MacOsIcloudBackend::new(),
                    ));
                }
                SyncBackend::Unsupported
            }
            #[cfg(not(any(feature = "macos-sync-test-app", feature = "macos-nightly-icloud")))]
            {
                #[cfg(feature = "sync-local-test-backend")]
                {
                    if let Some(synth) =
                        crate::sync::test_harness::SyntheticQaIcloudBackend::try_load(
                            local_dir, is_dev,
                        )
                    {
                        return SyncBackend::SyntheticQa(synth);
                    }
                }
                if MAC_REAL_ICLOUD_QUALIFIED && !is_dev {
                    return SyncBackend::MacOs(Arc::new(
                        crate::sync::icloud::native_macos::MacOsIcloudBackend::new(),
                    ));
                }
                SyncBackend::Unsupported
            }
        }
    }

    #[cfg(test)]
    pub fn inject_test_backend(
        &self,
        backend: Arc<crate::sync::icloud::simulated_backend::InjectedIcloudBackend>,
        is_dev_override: Option<bool>,
    ) {
        *self.backend.lock().unwrap_or_else(|e| e.into_inner()) = SyncBackend::Injected(backend);
        *self
            .test_is_dev_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = is_dev_override;
    }

    #[cfg(test)]
    pub fn set_test_space_override(&self, available_bytes: Option<u64>) {
        *self
            .test_space_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = available_bytes;
    }

    #[cfg(test)]
    pub fn set_test_worker_config(&self, config: Option<SyncWorkerConfig>) {
        *self
            .test_worker_config
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = config;
    }

    fn current_backend(&self) -> SyncBackend {
        self.backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn resolve_is_dev_flag(&self, backend: &SyncBackend) -> bool {
        #[cfg(test)]
        let ov = *self
            .test_is_dev_override
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        #[cfg(not(test))]
        let ov: Option<bool> = None;
        backend.resolve_is_dev(self.is_dev, ov)
    }

    fn worker_config(&self) -> SyncWorkerConfig {
        #[cfg(test)]
        if let Some(cfg) = self
            .test_worker_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return cfg;
        }
        SyncWorkerConfig::default()
    }

    fn space_provider(&self) -> Box<dyn AvailableSpaceProvider> {
        #[cfg(test)]
        if let Some(bytes) = *self
            .test_space_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Box::new(FixedSpaceProvider {
                available_bytes: bytes,
            });
        }
        let backend = self.current_backend();
        if let Ok(Some(avail)) = backend.available_disk_bytes(&self.local_dir) {
            return Box::new(FixedSpaceProvider {
                available_bytes: avail,
            });
        }
        Box::new(DefaultSpaceProvider)
    }

    pub fn platform_supported(&self) -> bool {
        #[cfg(test)]
        if self.current_backend().is_supported() {
            return true;
        }
        cfg!(target_os = "macos")
    }

    pub fn is_controls_enabled(&self) -> bool {
        self.current_backend().is_supported()
    }

    pub fn disabled_reason(&self) -> Option<&'static str> {
        if self.is_controls_enabled() {
            return None;
        }
        if !self.platform_supported() {
            Some("unsupported_platform")
        } else {
            Some("pending_qualification")
        }
    }

    fn require_enabled_backend(&self) -> AppResult<Arc<SyncBackend>> {
        let backend = self.current_backend();
        if !backend.is_supported() {
            return Err(sync_err(
                self.disabled_reason().unwrap_or("pending_qualification"),
            ));
        }
        Ok(Arc::new(backend))
    }

    fn invalidate_evidence_cache(&self) {
        *self
            .cached_evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn get_local_evidence_cached(&self, force_refresh: bool) -> AppResult<LocalRecoveryEvidence> {
        let runs_mtime = std::fs::metadata(self.local_dir.join(".sync-recovery/runs"))
            .and_then(|m| m.modified())
            .ok();
        if !force_refresh {
            let guard = self
                .cached_evidence
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((captured_at, cached_mtime, ref ev)) = *guard {
                if captured_at.elapsed() < EVIDENCE_CACHE_TTL && cached_mtime == runs_mtime {
                    return Ok(ev.clone());
                }
            }
        }
        let fresh =
            detect_local_evidence(&self.db).map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        *self
            .cached_evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), runs_mtime, fresh.clone()));
        Ok(fresh)
    }

    fn try_begin_exclusive_op(&self) -> AppResult<ExclusiveOpGuard> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }
        let (lock, _) = &*self.op_sync;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.teardown_in_progress || state.active.is_some() {
            return Err(sync_err("operation_in_progress"));
        }
        state.next_op_id = state.next_op_id.saturating_add(1);
        let op_id = state.next_op_id;
        let generation = state.generation;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_token = CancellationToken::new();
        state.active = Some(ActiveControllerOp {
            id: op_id,
            cancel_flag: Arc::clone(&cancel_flag),
            cancel_token: cancel_token.clone(),
        });
        Ok(ExclusiveOpGuard {
            op_sync: Arc::clone(&self.op_sync),
            op_id,
            generation,
            cancel_flag,
            cancel_token,
        })
    }

    pub fn cancel_active_operations(&self) {
        let (lock, _) = &*self.op_sync;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.saturating_add(1);
        if let Some(ref active) = state.active {
            active.cancel_flag.store(true, Ordering::Release);
            active.cancel_token.cancel();
        }
    }

    fn cancel_pending_pub_followup(&self) {
        let (lock, cvar) = &*self.pending_pub_followup;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.saturating_add(1);
        st.target = None;
        cvar.notify_all();
    }

    fn clear_pending_pub_pause_state(&self) {
        self.pending_pub_siblings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .pending_pub_pause_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn record_reconcile_pause_state(&self, rec: &crate::sync::reconcile::ReconcileReport) -> bool {
        if !rec.sibling_libraries.is_empty() {
            let sibs: Vec<String> = rec
                .sibling_libraries
                .iter()
                .map(|id| id.as_str().to_string())
                .collect();
            *self
                .pending_pub_siblings
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = sibs;
            *self
                .pending_pub_pause_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some("ambiguous_sibling_libraries".to_string());
            return true;
        }
        self.pending_pub_siblings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Some(ref err_str) = rec.unresolved_discovery_reason {
            let lower = err_str.to_ascii_lowercase();
            let code = if lower.contains("remote_library_missing") {
                Some("remote_library_missing")
            } else if lower.contains("quota") {
                Some("quota_exceeded")
            } else if lower.contains("low_disk_space") || lower.contains("enospc") {
                Some("low_disk_space")
            } else if lower.contains("offline") {
                Some("offline")
            } else if lower.contains("unsupported") {
                Some("remote_format_unsupported")
            } else {
                Some("incomplete_discovery")
            };
            *self
                .pending_pub_pause_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = code.map(str::to_string);
            return matches!(
                code,
                Some("remote_format_unsupported") | Some("remote_library_missing")
            );
        }
        *self
            .pending_pub_pause_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        false
    }

    fn clear_cached_handles(&self) -> usize {
        let prev_count = {
            let mut p = self.previews.lock().unwrap_or_else(|e| e.into_inner());
            let n = p.len();
            p.clear();
            n
        };
        self.inspections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.legacy_reset_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .legacy_reset_verification_blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        prev_count
    }

    fn invalidate_all_handles(&self) -> usize {
        self.cancel_active_operations();
        self.clear_cached_handles()
    }

    /// Reserve teardown ownership in `OpSyncState` BEFORE draining in-flight
    /// work so no new check/preview/confirm/retry/resume can acquire the slot
    /// or insert fresh handles while teardown runs. Clears handles before AND
    /// after draining, returning an RAII `TeardownGuard` that keeps teardown
    /// reserved until the caller completes (or unwinds).
    fn begin_teardown_and_wait_for_active_ops(
        &self,
        timeout: Duration,
    ) -> AppResult<(TeardownGuard, usize)> {
        self.cancel_pending_pub_followup();
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.op_sync;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while state.teardown_in_progress {
            let now = Instant::now();
            if now >= deadline {
                return Err(sync_err("operation_busy_timeout"));
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, res) = cvar
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if res.timed_out() && state.teardown_in_progress {
                return Err(sync_err("operation_busy_timeout"));
            }
        }
        state.teardown_in_progress = true;
        state.generation = state.generation.saturating_add(1);
        if let Some(ref active) = state.active {
            active.cancel_flag.store(true, Ordering::Release);
            active.cancel_token.cancel();
        }
        drop(state);

        let guard = TeardownGuard {
            op_sync: Arc::clone(&self.op_sync),
        };
        let mut invalidated = self.clear_cached_handles();

        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while state.active.is_some() {
            let now = Instant::now();
            if now >= deadline {
                return Err(sync_err("operation_busy_timeout"));
            }
            let wait = deadline.saturating_duration_since(now);
            let (g, res) = cvar
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner());
            state = g;
            if res.timed_out() && state.active.is_some() {
                return Err(sync_err("operation_busy_timeout"));
            }
        }
        drop(state);

        invalidated += self.clear_cached_handles();
        Ok((guard, invalidated))
    }

    pub fn shutdown_signals(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.cancel_pending_pub_followup();
        self.clear_active_resolved_container();
        self.invalidate_all_handles();
    }

    fn set_active_resolved_container(
        &self,
        dest: DestinationKey,
        resolved: ResolvedIcloudContainer,
    ) {
        *self
            .active_resolved_container
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((dest, resolved));
    }

    fn clear_active_resolved_container(&self) {
        *self
            .active_resolved_container
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Signal shutdown, cancel any pending follow-up and in-flight controller
    /// operations, and wait boundedly for an active operation to unwind before
    /// `Core::shutdown` tears down SQLite/worker resources.
    pub fn shutdown_and_wait(&self, timeout: Duration) {
        self.shutting_down.store(true, Ordering::Release);
        let _ = self.begin_teardown_and_wait_for_active_ops(timeout);
    }

    /// Resolve the iCloud container AND ensure bounded cancellable native
    /// metadata gathering completes before any directory walk, inventory, or
    /// worker handoff (since macOS resets gathering readiness on every resolve).
    fn resolve_and_gather(
        &self,
        backend: &SyncBackend,
        is_dev: bool,
        consent: &IcloudConsent,
        cancel: &AtomicBool,
    ) -> AppResult<ResolvedIcloudContainer> {
        if cancel.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }
        let resolved = resolve_icloud_container(backend, is_dev, consent, DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if cancel.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }
        backend
            .ensure_metadata_gathered(resolved.root(), cancel, DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if cancel.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }
        Ok(resolved)
    }

    fn staging_dir(&self) -> PathBuf {
        self.local_dir.join(".sync-staging").join("icloud")
    }

    /// Emit ONLY a minimal redacted signal on the general `sync:status-changed`
    /// broadcast channel (ZERO book titles, paths, library/account IDs, or raw
    /// errors). UI surfaces fetch scoped details via `library_sync_get_status`.
    pub(crate) fn emit_status_changed(&self) {
        let signal = match self.get_status() {
            Ok(snap) => RedactedStatusChangedSignal {
                controls_enabled: snap.controls_enabled,
                state: snap.state,
                has_error: snap.error_code.is_some(),
                pending_uploads: snap
                    .connected_library
                    .as_ref()
                    .map(|c| c.pending_uploads)
                    .or_else(|| snap.paused_account_info.as_ref().map(|p| p.pending_upload_count))
                    .unwrap_or(0),
                pending_downloads: snap
                    .connected_library
                    .as_ref()
                    .map(|c| c.pending_downloads)
                    .unwrap_or(0),
                last_verified_sync_at: snap
                    .connected_library
                    .as_ref()
                    .and_then(|c| c.last_verified_sync_at),
            },
            Err(_) => RedactedStatusChangedSignal {
                controls_enabled: self.is_controls_enabled(),
                state: "error".to_string(),
                has_error: true,
                pending_uploads: 0,
                pending_downloads: 0,
                last_verified_sync_at: None,
            },
        };
        self.host.emit_json(SYNC_STATUS_CHANGED_EVENT, &signal);
    }

    /// True if ANY persisted destination (including inactive `paused_*` or
    /// `disconnected` rows) or non-local committed recovery run references
    /// `(icloud, account_id)`. Used so failed post-commit first setups keep
    /// their opaque account identity mapping intact for safe same-account retry
    /// while still revoking upload consent.
    fn account_has_any_persisted_destination_or_run(&self, account_id: &str) -> AppResult<bool> {
        let conn = self.db.reader();
        conn.query_row(
            "SELECT
                EXISTS(
                    SELECT 1 FROM sync_destinations
                    WHERE provider = ?1 AND account_id = ?2
                )
                OR EXISTS(
                    SELECT 1 FROM sync_recovery_runs
                    WHERE provider = ?1 AND account_id = ?2
                      AND scenario != 'legacy_local_copy_back'
                )",
            params![ICLOUD_PROVIDER_NAME, account_id],
            |r| r.get(0),
        )
        .map_err(|_| sync_err("recovery_failed"))
    }

    fn verify_destination_isolation(&self, dest: &DestinationKey) -> AppResult<()> {
        let iso = check_destination_isolation_on(&self.db.reader(), dest)
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        if !iso.safe {
            return Err(sync_err("cross_destination_history_blocked"));
        }
        Ok(())
    }

    /// True if `(provider, account_id, library_id)` previously proved remote
    /// existence (confirmed self or peer manifest, confirmed remote blob,
    /// applied/seen remote writer generation, completed join of an existing v2
    /// library, or completed legacy baseline migration). An empty local library
    /// connected to an empty iCloud container that never wrote any remote
    /// objects returns `false`; a missing previously established bound library
    /// returns `true` and is NEVER treated as proof of a fresh account.
    /// True ONLY when `run_id` has a validated on-disk journal proving it was a
    /// fresh new-baseline legacy migration with explicitly zero prior remote
    /// writers on `dest` (`will_publish_new_baseline == true` and
    /// `expected_remote_writers_at_preview == Some(false)`). Older journals
    /// missing that field (`None`) or runs that observed remote writers
    /// (`Some(true)`) return `false` (fail closed).
    fn is_proven_fresh_legacy_migration_run(&self, run_id: &str, dest: &DestinationKey) -> bool {
        self.read_validated_disk_journal(run_id).is_ok_and(|j| {
            j.run_id == run_id
                && j.scenario == RecoveryScenario::LegacyMigrateToV2
                && j.provider.as_deref() == Some(dest.provider.as_str())
                && j.account_id.as_deref() == Some(dest.account_id.as_str())
                && j.library_id.as_deref() == Some(dest.library_id.as_str())
                && j.will_publish_new_baseline
                && j.expected_remote_writers_at_preview == Some(false)
        })
    }

    fn destination_was_previously_established(&self, dest: &DestinationKey) -> AppResult<bool> {
        let conn = self.db.reader();
        let established_in_db: bool = conn
            .query_row(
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
                )
                OR EXISTS(
                    SELECT 1 FROM sync_recovery_runs
                    WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                      AND (
                          (scenario = 'join_existing_v2' AND phase IN ('db_committed', 'publishing', 'completed', 'cancelled'))
                          OR (scenario = 'legacy_migrate_to_v2' AND phase = 'completed' AND baseline_id IS NOT NULL)
                      )
                )",
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get(0),
            )
            .map_err(|_| sync_err("recovery_failed"))?;
        if established_in_db {
            return Ok(true);
        }

        // Any committed/publishing/cancelled `legacy_migrate_to_v2` run whose
        // validated journal cannot prove a fresh new-baseline setup with zero
        // prior writers (`Some(true)`, pre-upgrade `None`, or missing journal)
        // MUST fail closed as previously established rather than being treated
        // as an interrupted fresh setup.
        let mut stmt = conn
            .prepare(
                "SELECT run_id FROM sync_recovery_runs
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND scenario = 'legacy_migrate_to_v2'
                   AND phase IN ('db_committed', 'publishing', 'completed', 'cancelled')",
            )
            .map_err(|_| sync_err("recovery_failed"))?;
        let legacy_run_ids: Vec<String> = stmt
            .query_map(
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .map_err(|_| sync_err("recovery_failed"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| sync_err("recovery_failed"))?;
        drop(stmt);
        drop(conn);

        Ok(legacy_run_ids
            .iter()
            .any(|run_id| !self.is_proven_fresh_legacy_migration_run(run_id, dest)))
    }

    /// True ONLY when `(icloud, opaque_account_id, lib_id)` is a proven
    /// same-account interrupted initial setup (`empty_destination` or a
    /// journal-proven fresh `legacy_migrate_to_v2`, disconnected, never
    /// confirmed remotely).
    fn is_proven_interrupted_initial_setup(
        &self,
        opaque_account_id: &str,
        lib_id: &LibraryId,
    ) -> AppResult<bool> {
        let dest = DestinationKey::new(ICLOUD_PROVIDER_NAME, opaque_account_id, lib_id.clone())
            .map_err(|_| sync_err("recovery_failed"))?;
        if self.destination_was_previously_established(&dest)? {
            return Ok(false);
        }
        let conn = self.db.reader();
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT status, is_active FROM sync_destinations
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                params![ICLOUD_PROVIDER_NAME, opaque_account_id, lib_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| sync_err("recovery_failed"))?;
        let Some((status, is_active)) = row else {
            return Ok(false);
        };
        if status != "disconnected" || is_active != 0 {
            return Ok(false);
        }
        let latest_run: Option<(String, String, String)> = conn
            .query_row(
                "SELECT run_id, scenario, phase FROM sync_recovery_runs
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND scenario != 'legacy_local_copy_back'
                 ORDER BY rowid DESC
                 LIMIT 1",
                params![ICLOUD_PROVIDER_NAME, opaque_account_id, lib_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| sync_err("recovery_failed"))?;
        drop(conn);
        Ok(match latest_run {
            Some((_, scenario, phase))
                if scenario == "empty_destination"
                    && matches!(
                        phase.as_str(),
                        "cancelled" | "failed" | "db_committed" | "publishing"
                    ) =>
            {
                true
            }
            Some((run_id, scenario, phase))
                if scenario == "legacy_migrate_to_v2"
                    && matches!(
                        phase.as_str(),
                        "cancelled" | "failed" | "db_committed" | "publishing"
                    ) =>
            {
                self.is_proven_fresh_legacy_migration_run(&run_id, &dest)
            }
            _ => false,
        })
    }

    /// Resolve the destination `LibraryId` when complete iCloud container
    /// discovery reports zero v2 libraries:
    /// - Fresh account (no prior iCloud destination for `opaque_account_id`):
    ///   ALWAYS uses the canonical `default` library ID (`Documents/v2/libraries/default/`).
    /// - Proven same-account interrupted initial setup (`empty_destination` or
    ///   journal-proven fresh `legacy_migrate_to_v2`, disconnected, never
    ///   confirmed remotely, and isolated) OR a never-published empty setup
    ///   (`empty_destination`, `completed`, zero remote objects ever
    ///   confirmed): resumes its exact original destination ID.
    /// - Previously confirmed/established bound library (or ambiguous prior
    ///   destinations for this account) now missing from iCloud Drive: FAILS
    ///   CLOSED with `remote_library_missing` — a missing bound library is
    ///   never proof of a fresh account.
    fn resolve_empty_discovery_library_id(&self, opaque_account_id: &str) -> AppResult<LibraryId> {
        let rows: Vec<(String, String, i64)> = {
            let conn = self.db.reader();
            let mut stmt = conn
                .prepare(
                    "SELECT library_id, status, is_active FROM sync_destinations
                     WHERE provider = ?1 AND account_id = ?2
                     ORDER BY updated_at DESC, rowid DESC",
                )
                .map_err(|_| sync_err("recovery_failed"))?;
            let mapped = stmt
                .query_map(params![ICLOUD_PROVIDER_NAME, opaque_account_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|_| sync_err("recovery_failed"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| sync_err("recovery_failed"))?;
            mapped
        };

        if rows.is_empty() {
            return Ok(default_icloud_library_id());
        }
        if rows.len() > 1 {
            return Err(sync_err("remote_library_missing"));
        }

        let (lib_raw, status, is_active) = &rows[0];
        let lib_id = LibraryId::parse(lib_raw).map_err(|_| sync_err("recovery_failed"))?;
        let dest = DestinationKey::new(ICLOUD_PROVIDER_NAME, opaque_account_id, lib_id.clone())
            .map_err(|_| sync_err("recovery_failed"))?;

        if self.destination_was_previously_established(&dest)? {
            return Err(sync_err("remote_library_missing"));
        }

        let latest_run: Option<(String, String, String)> = {
            let conn = self.db.reader();
            conn.query_row(
                "SELECT run_id, scenario, phase FROM sync_recovery_runs
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND scenario != 'legacy_local_copy_back'
                 ORDER BY rowid DESC
                 LIMIT 1",
                params![ICLOUD_PROVIDER_NAME, opaque_account_id, lib_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| sync_err("recovery_failed"))?
        };

        let is_proven_never_published_same_account = status == "disconnected"
            && *is_active == 0
            && match latest_run {
                Some((_, scenario, phase))
                    if scenario == "empty_destination"
                        && matches!(
                            phase.as_str(),
                            "cancelled" | "failed" | "db_committed" | "publishing" | "completed"
                        ) =>
                {
                    true
                }
                Some((run_id, scenario, phase))
                    if scenario == "legacy_migrate_to_v2"
                        && matches!(
                            phase.as_str(),
                            "cancelled" | "failed" | "db_committed" | "publishing"
                        ) =>
                {
                    self.is_proven_fresh_legacy_migration_run(&run_id, &dest)
                }
                _ => false,
            };

        if is_proven_never_published_same_account {
            return Ok(lib_id);
        }

        Err(sync_err("remote_library_missing"))
    }

    fn has_rolling_back_run(&self) -> AppResult<bool> {
        let ev = self.get_local_evidence_cached(true)?;
        Ok(ev.incomplete_recovery_run_ids.iter().any(|run_id| {
            self.read_validated_disk_journal(run_id)
                .is_ok_and(|j| j.phase == RecoveryRunPhase::RollingBack)
        }))
    }

    fn destination_has_unfinished_cancelled_setup_in_runs(
        &self,
        runs: &[RecoveryRunRecord],
        dest: &DestinationKey,
    ) -> bool {
        let latest = runs.iter().rev().find(|r| {
            !r.scenario.is_local_only()
                && r.provider.as_deref() == Some(dest.provider.as_str())
                && r.account_id.as_deref() == Some(dest.account_id.as_str())
                && r.library_id.as_deref() == Some(dest.library_id.as_str())
        });
        latest.is_some_and(|r| {
            let effective_phase = self
                .read_validated_disk_journal(&r.run_id)
                .ok()
                .filter(|j| j.phase == RecoveryRunPhase::RollingBack)
                .map(|j| j.phase)
                .unwrap_or(r.phase);
            matches!(
                effective_phase,
                RecoveryRunPhase::Cancelled
                    | RecoveryRunPhase::Failed
                    | RecoveryRunPhase::RollingBack
                    | RecoveryRunPhase::RolledBack
            )
        })
    }

    /// True when the latest recovery run for `dest` ended in a cancelled /
    /// failed / rolled-back state without completing initial setup. Such a
    /// destination must require explicit disconnect + fresh preview & approval
    /// instead of bypassing unfinished baseline publication via
    /// `same_account_resumable`. Fails closed if recovery run inventory cannot
    /// be loaded cleanly.
    fn destination_has_unfinished_cancelled_setup(
        &self,
        dest: &DestinationKey,
    ) -> AppResult<bool> {
        let runs = load_recovery_runs(&self.db)
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        Ok(self.destination_has_unfinished_cancelled_setup_in_runs(&runs, dest))
    }

    fn find_pending_publication_run_in_runs(
        &self,
        runs: &[RecoveryRunRecord],
        dest: &DestinationKey,
    ) -> Option<RecoveryRunRecord> {
        runs.iter()
            .rev()
            .find(|r| {
                let disk_rolling_back = self
                    .read_validated_disk_journal(&r.run_id)
                    .is_ok_and(|j| j.phase == RecoveryRunPhase::RollingBack);
                !disk_rolling_back
                    && !r.scenario.is_local_only()
                    && matches!(
                        r.phase,
                        RecoveryRunPhase::DbCommitted | RecoveryRunPhase::Publishing
                    )
                    && r.provider.as_deref() == Some(dest.provider.as_str())
                    && r.account_id.as_deref() == Some(dest.account_id.as_str())
                    && r.library_id.as_deref() == Some(dest.library_id.as_str())
            })
            .cloned()
    }

    fn find_pending_publication_run(
        &self,
        dest: &DestinationKey,
    ) -> AppResult<Option<RecoveryRunRecord>> {
        let runs = load_recovery_runs(&self.db)
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        Ok(self.find_pending_publication_run_in_runs(&runs, dest))
    }

    /// When a confirmed active destination still has an unfinalized M5a
    /// `Publishing` / `DbCommitted` run, M5a `resume_recovery_cancellable`
    /// remains the sole publication owner until remote confirmation succeeds
    /// and finalizes the run + migration baseline.
    ///
    /// Performs guarded container resolution + gathering BEFORE reading
    /// `current_account_token()` (so cold macOS backends authorize cleanly),
    /// then checks live account identity BEFORE constructing `IcloudProvider`
    /// so sign-out or account swap reaches M5a's durable no-provider pause path.
    fn finalize_pending_publication_if_needed(
        &self,
        backend: &Arc<SyncBackend>,
        active_dest: &DestinationRecord,
        consent: &IcloudConsent,
        op_guard: &ExclusiveOpGuard,
    ) -> AppResult<FinalizationOutcome> {
        if self.has_rolling_back_run()? {
            return Err(sync_err("recovery_rollback_in_progress"));
        }
        self.verify_destination_isolation(&active_dest.destination)?;
        let Some(pending_run) = self.find_pending_publication_run(&active_dest.destination)? else {
            return Ok(FinalizationOutcome::Completed);
        };
        if op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }

        // Resolve & gather FIRST (using already-verified persisted consent) so
        // a cold `MacOsIcloudBackend` authorizes container access BEFORE reading
        // `current_account_token()`, while still NOT constructing `IcloudProvider`
        // until live account equality is verified!
        let is_dev = self.resolve_is_dev_flag(backend);
        let resolved =
            self.resolve_and_gather(backend.as_ref(), is_dev, consent, &op_guard.cancel_flag)?;
        if op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }

        let bound_token = load_bound_account_token(
            &self.secrets,
            backend.as_ref(),
            &active_dest.destination.account_id,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        let live_token = backend
            .current_account_token()
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        let observed_id = match live_token {
            Some(ref live) if live.token_equals(bound_token.as_ref()) => {
                Some(active_dest.destination.account_id.as_str())
            }
            Some(_) => Some("icloud-unmatched-account"),
            None => None,
        };

        if op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }

        // Handle sign-out / account swap BEFORE constructing `IcloudProvider`
        // (which would otherwise fail before M5a can durably pause the binding!).
        if observed_id != Some(active_dest.destination.account_id.as_str()) {
            drop(resolved);
            let err_code = if observed_id.is_none() {
                "account_signed_out"
            } else {
                "account_mismatch"
            };
            match resume_recovery_cancellable::<
                crate::sync::icloud::ReadOnlyIcloudProvider<SyncBackend>,
            >(
                &self.db,
                &pending_run.run_id,
                None,
                PublicationRuntimeMode::Production,
                observed_id,
                Some(&op_guard.cancel_token),
                None,
            ) {
                Err(RecoveryError::AccountChanged { .. }) | Ok(_) => {
                    self.clear_pending_pub_pause_state();
                    *self
                        .startup_error_code
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(err_code.to_string());
                    self.invalidate_evidence_cache();
                    if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
                        self.emit_status_changed();
                    }
                    return Ok(FinalizationOutcome::PausedNeedsUser);
                }
                Err(other) => {
                    // Surface any durable pause failure instead of silently
                    // treating the binding as paused!
                    return Err(sync_err(map_recovery_err_code(&other)));
                }
            }
        }

        let resolved_for_verify = resolved.clone();
        let mut provider = IcloudProvider::new(
            Arc::clone(backend),
            resolved,
            active_dest.destination.library_id.clone(),
            Arc::clone(&bound_token),
            self.staging_dir(),
            IcloudProviderConfig::default(),
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        if op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }

        let rep = resume_recovery_cancellable(
            &self.db,
            &pending_run.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::Production,
            observed_id,
            Some(&op_guard.cancel_token),
            None,
        )
        .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        self.invalidate_evidence_cache();

        if op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }

        if rep.final_phase == RecoveryRunPhase::Completed {
            self.clear_pending_pub_pause_state();
            let _ = self.promote_legacy_reset_if_upload_verified(
                backend,
                &resolved_for_verify,
                &bound_token,
                &active_dest.destination,
                &op_guard.cancel_flag,
            );
            return Ok(FinalizationOutcome::Completed);
        }

        if let Some(ref rec) = rep.reconcile_report {
            if self.record_reconcile_pause_state(rec) {
                return Ok(FinalizationOutcome::PausedNeedsUser);
            }
        }
        Ok(FinalizationOutcome::StillPending)
    }

    /// Arrange a single-owner, cancellable background follow-up that retries
    /// M5a's verified publication finalization while the approved binding
    /// remains active and the app stays open — without requiring another
    /// button click or app relaunch. Automatically attaches the single
    /// `SyncWorker` once M5a reaches `Completed`, pauses cleanly if user
    /// action is required (siblings/account), and stops immediately on
    /// disconnect, local reset, rollback, or shutdown.
    fn schedule_pending_publication_followup(self: &Arc<Self>, dest: DestinationKey) {
        if self.shutting_down.load(Ordering::Acquire)
            || !self.is_controls_enabled()
            || self.sync_worker.is_active()
        {
            return;
        }
        let my_gen = {
            let (lock, cvar) = &*self.pending_pub_followup;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.running && st.target.as_ref() == Some(&dest) {
                return;
            }
            st.generation = st.generation.saturating_add(1);
            st.running = true;
            st.target = Some(dest.clone());
            cvar.notify_all();
            st.generation
        };

        let ctrl = Arc::clone(self);
        if std::thread::Builder::new()
            .name("quill-sync-pending-pub-followup".into())
            .spawn(move || {
                ctrl.run_pending_publication_followup_loop(dest, my_gen);
            })
            .is_err()
        {
            let (lock, _) = &*self.pending_pub_followup;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation == my_gen {
                st.running = false;
                st.target = None;
            }
        }
    }

    fn run_pending_publication_followup_loop(self: &Arc<Self>, dest: DestinationKey, my_gen: u64) {
        let base_interval = self
            .worker_config()
            .local_edit_debounce
            .clamp(Duration::from_millis(25), Duration::from_secs(2));
        let mut wait_dur = base_interval;

        loop {
            {
                let (lock, cvar) = &*self.pending_pub_followup;
                let st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if st.generation != my_gen || self.shutting_down.load(Ordering::Acquire) {
                    return;
                }
                let (st_after, _) = cvar
                    .wait_timeout(st, wait_dur)
                    .unwrap_or_else(|e| e.into_inner());
                if st_after.generation != my_gen || self.shutting_down.load(Ordering::Acquire) {
                    return;
                }
            }

            if self.sync_worker.is_active() || self.has_rolling_back_run().unwrap_or(true) {
                break;
            }
            let Ok(op_guard) = self.try_begin_exclusive_op() else {
                // Another op or teardown is running; recheck next tick (teardown
                // cancels `my_gen` so the next wait exits immediately).
                wait_dur = base_interval;
                continue;
            };

            let active_opt = load_active_destination(&self.db)
                .ok()
                .flatten()
                .filter(|d| d.destination == dest && d.status == DestinationStatus::Active && d.is_active);
            let Some(active_dest) = active_opt else {
                break;
            };
            if let Err(err) = self.verify_destination_isolation(&dest) {
                let code = err
                    .to_string()
                    .strip_prefix("sync_error:")
                    .unwrap_or("cross_destination_history_blocked")
                    .to_string();
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(code.clone());
                *self
                    .pending_pub_pause_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(code);
                self.emit_status_changed();
                break;
            }
            match self.find_pending_publication_run(&dest) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
            let Ok(consent) = verify_persisted_sync_consent(
                &self.secrets,
                &self.device.device_uuid,
                &active_dest.destination,
            ) else {
                break;
            };

            let outcome = self.resume_confirmed_destination_blocking(
                active_dest,
                consent,
                false,
                &op_guard,
                false,
            );
            drop(op_guard);

            match outcome {
                FinalizationOutcome::Completed | FinalizationOutcome::PausedNeedsUser => break,
                FinalizationOutcome::StillPending => {
                    wait_dur = (wait_dur * 2).min(Duration::from_secs(5));
                }
            }
        }

        let (lock, _) = &*self.pending_pub_followup;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.generation == my_gen {
            st.running = false;
            st.target = None;
        }
    }

    // -------------------------------------------------------------------------
    // Non-blocking startup resume (confirmed destination + verified consent ONLY)
    // -------------------------------------------------------------------------

    /// Spawn at most ONE background thread to resume a previously confirmed,
    /// active iCloud destination with valid local persisted consent.
    ///
    /// Performs ZERO synchronous disk/file probes during `Core::boot` — all
    /// SQLite/disk checks and provider resolution run off the startup thread.
    /// Strictly inert (spawns ZERO threads, makes ZERO provider calls) when
    /// controls are disabled (ordinary builds, Windows).
    pub fn maybe_resume_confirmed_destination_async(self: &Arc<Self>) {
        if self.shutting_down.load(Ordering::Acquire) || !self.is_controls_enabled() {
            return;
        }
        if self.sync_worker.is_active() {
            return;
        }
        if self
            .boot_resume_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let ctrl = Arc::clone(self);
        if std::thread::Builder::new()
            .name("quill-sync-boot-resume".into())
            .spawn(move || {
                ctrl.run_boot_resume_off_startup();
            })
            .is_err()
        {
            self.boot_resume_started.store(false, Ordering::Release);
        }
    }

    fn run_boot_resume_off_startup(self: &Arc<Self>) {
        if self.shutting_down.load(Ordering::Acquire) || self.sync_worker.is_active() {
            return;
        }
        // Acquire exclusive op guard BEFORE inspecting cached binding/consent
        // so teardown (disconnect / reset) can never race with boot resume!
        let Ok(op_guard) = self.try_begin_exclusive_op() else {
            self.boot_resume_started.store(false, Ordering::Release);
            return;
        };
        let Ok(Some(active_dest)) = load_active_destination(&self.db) else {
            self.boot_resume_started.store(false, Ordering::Release);
            return;
        };
        if active_dest.destination.provider != ICLOUD_PROVIDER_NAME
            || active_dest.status != DestinationStatus::Active
            || !active_dest.is_active
        {
            self.boot_resume_started.store(false, Ordering::Release);
            return;
        }
        // Fail closed on ANY recovery inventory / DB error OR cross-destination
        // single-library history isolation conflict BEFORE attaching a worker!
        if let Err(err) = self.verify_destination_isolation(&active_dest.destination) {
            let code = err
                .to_string()
                .strip_prefix("sync_error:")
                .unwrap_or("cross_destination_history_blocked")
                .to_string();
            *self
                .startup_error_code
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(code);
            self.boot_resume_started.store(false, Ordering::Release);
            self.emit_status_changed();
            return;
        }
        let runs = match load_recovery_runs(&self.db) {
            Ok(r) => r,
            Err(err) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Some(map_recovery_err_code(&err).to_string());
                self.boot_resume_started.store(false, Ordering::Release);
                self.emit_status_changed();
                return;
            }
        };
        let ev = match self.get_local_evidence_cached(true) {
            Ok(e) => e,
            Err(_) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some("recovery_failed".to_string());
                self.boot_resume_started.store(false, Ordering::Release);
                self.emit_status_changed();
                return;
            }
        };
        if self
            .find_incomplete_run_requiring_user(
                &ev.incomplete_recovery_run_ids,
                &runs,
                Some(&active_dest.destination),
            )
            .is_some()
        {
            self.boot_resume_started.store(false, Ordering::Release);
            return;
        }
        let Ok(consent) = verify_persisted_sync_consent(
            &self.secrets,
            &self.device.device_uuid,
            &active_dest.destination,
        ) else {
            self.boot_resume_started.store(false, Ordering::Release);
            return;
        };
        let dest_for_followup = active_dest.destination.clone();
        let outcome =
            self.resume_confirmed_destination_blocking(active_dest, consent, true, &op_guard, true);
        drop(op_guard);
        if outcome == FinalizationOutcome::StillPending {
            self.schedule_pending_publication_followup(dest_for_followup);
        }
    }

    fn resume_confirmed_destination_blocking(
        self: &Arc<Self>,
        active_dest: DestinationRecord,
        consent: IcloudConsent,
        run_launch_pass: bool,
        op_guard: &ExclusiveOpGuard,
        allow_boot_reset_on_pause: bool,
    ) -> FinalizationOutcome {
        if self.shutting_down.load(Ordering::Acquire)
            || op_guard.is_cancelled()
            || self.sync_worker.is_active()
        {
            return FinalizationOutcome::PausedNeedsUser;
        }
        let Ok(backend) = self.require_enabled_backend() else {
            return FinalizationOutcome::PausedNeedsUser;
        };

        // Keep one publication owner: if M5a's initial publication is still in
        // `Publishing`/`DbCommitted`, finalize it via M5a FIRST before ever
        // attaching `SyncWorker`!
        match self.finalize_pending_publication_if_needed(
            &backend,
            &active_dest,
            &consent,
            op_guard,
        ) {
            Ok(FinalizationOutcome::Completed) => {}
            Ok(FinalizationOutcome::StillPending) => {
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::StillPending;
            }
            Ok(FinalizationOutcome::PausedNeedsUser) => {
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
            Err(err) => {
                if op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
                    return FinalizationOutcome::PausedNeedsUser;
                }
                let code = err
                    .to_string()
                    .strip_prefix("sync_error:")
                    .unwrap_or("sync_failed")
                    .to_string();
                if code == "cancelled" {
                    return FinalizationOutcome::PausedNeedsUser;
                }
                let is_retryable = matches!(
                    code.as_str(),
                    "offline" | "container_unavailable" | "placeholder_pending"
                );
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(code.clone());
                if !is_retryable {
                    *self
                        .pending_pub_pause_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(code);
                }
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return if is_retryable {
                    FinalizationOutcome::StillPending
                } else {
                    FinalizationOutcome::PausedNeedsUser
                };
            }
        }

        if self.shutting_down.load(Ordering::Acquire) || op_guard.is_cancelled() {
            return FinalizationOutcome::PausedNeedsUser;
        }

        let Ok(Some(fresh_active)) = load_active_destination(&self.db) else {
            if allow_boot_reset_on_pause {
                self.boot_resume_started.store(false, Ordering::Release);
            }
            self.emit_status_changed();
            return FinalizationOutcome::PausedNeedsUser;
        };
        if fresh_active.destination != active_dest.destination
            || fresh_active.status != DestinationStatus::Active
            || !fresh_active.is_active
        {
            if allow_boot_reset_on_pause {
                self.boot_resume_started.store(false, Ordering::Release);
            }
            self.emit_status_changed();
            return FinalizationOutcome::PausedNeedsUser;
        }

        if let Err(err) = self.verify_destination_isolation(&fresh_active.destination) {
            let code = err
                .to_string()
                .strip_prefix("sync_error:")
                .unwrap_or("cross_destination_history_blocked")
                .to_string();
            *self
                .startup_error_code
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(code);
            if allow_boot_reset_on_pause {
                self.boot_resume_started.store(false, Ordering::Release);
            }
            self.emit_status_changed();
            return FinalizationOutcome::PausedNeedsUser;
        }

        let token = BindingToken {
            destination: fresh_active.destination.clone(),
            binding_epoch: fresh_active.binding_epoch,
        };
        let is_dev = self.resolve_is_dev_flag(&backend);
        let resolved = match self.resolve_and_gather(
            backend.as_ref(),
            is_dev,
            &consent,
            &op_guard.cancel_flag,
        ) {
            Ok(r) => r,
            Err(err) => {
                let code = err
                    .to_string()
                    .strip_prefix("sync_error:")
                    .unwrap_or("container_unavailable")
                    .to_string();
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(code);
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
        };

        if self.shutting_down.load(Ordering::Acquire) || op_guard.is_cancelled() {
            return FinalizationOutcome::PausedNeedsUser;
        }

        match verify_or_pause_exact_binding(&self.db, &self.secrets, backend.as_ref(), &token) {
            Ok(AccountVerification::Matched) => {}
            Ok(AccountVerification::SignedOut) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some("account_signed_out".to_string());
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
            Ok(AccountVerification::MismatchedAccount) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some("account_mismatch".to_string());
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
            Err(err) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(map_icloud_err_code(&err).to_string());
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
        }

        let bound_token = match load_bound_account_token(
            &self.secrets,
            backend.as_ref(),
            &token.destination.account_id,
        ) {
            Ok(t) => t,
            Err(err) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(map_icloud_err_code(&err).to_string());
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
        };

        let resolved_for_cache = resolved.clone();
        let bound_for_verify = Arc::clone(&bound_token);
        let dest_for_cache = token.destination.clone();
        let provider = match IcloudProvider::new(
            Arc::clone(&backend),
            resolved,
            token.destination.library_id.clone(),
            bound_token,
            self.staging_dir(),
            IcloudProviderConfig::default(),
        ) {
            Ok(p) => p,
            Err(err) => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(map_icloud_err_code(&err).to_string());
                if allow_boot_reset_on_pause {
                    self.boot_resume_started.store(false, Ordering::Release);
                }
                self.emit_status_changed();
                return FinalizationOutcome::PausedNeedsUser;
            }
        };

        if self.shutting_down.load(Ordering::Acquire) || op_guard.is_cancelled() {
            return FinalizationOutcome::PausedNeedsUser;
        }

        let mut cfg = self.worker_config();
        cfg.run_launch_pass = run_launch_pass;
        match self.sync_worker.attach(
            token,
            PublicationRuntimeMode::Production,
            &consent,
            provider,
            cfg,
        ) {
            Ok(_) => {
                self.set_active_resolved_container(
                    dest_for_cache.clone(),
                    resolved_for_cache.clone(),
                );
                let _ = self.promote_legacy_reset_if_upload_verified(
                    &backend,
                    &resolved_for_cache,
                    &bound_for_verify,
                    &dest_for_cache,
                    &op_guard.cancel_flag,
                );
                let _ = self.refresh_interrupted_legacy_reset_if_needed(
                    &backend,
                    &resolved_for_cache,
                    &bound_for_verify,
                    &dest_for_cache,
                    &op_guard.cancel_flag,
                );
                self.clear_pending_pub_pause_state();
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                self.emit_status_changed();
                FinalizationOutcome::Completed
            }
            Err(err) => {
                let code = map_icloud_err_code(&err);
                if code != "worker_already_active" {
                    *self
                        .startup_error_code
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(code.to_string());
                    if allow_boot_reset_on_pause {
                        self.boot_resume_started.store(false, Ordering::Release);
                    }
                    self.emit_status_changed();
                }
                FinalizationOutcome::PausedNeedsUser
            }
        }
    }

    // -------------------------------------------------------------------------
    // 1. Local-only status snapshot (ZERO provider calls!)
    // -------------------------------------------------------------------------

    pub fn get_status(&self) -> AppResult<LibrarySyncStatusSnapshot> {
        let platform_supported = self.platform_supported();
        let controls_enabled = self.is_controls_enabled();
        let disabled_reason = self.disabled_reason().map(str::to_string);

        // Short-circuit immediately on disabled builds & Windows with ZERO
        // filesystem probes and ZERO SQLite recovery scans!
        if !controls_enabled {
            return Ok(LibrarySyncStatusSnapshot {
                platform_supported,
                controls_enabled: false,
                disabled_reason,
                state: "disabled".to_string(),
                connected_library: None,
                paused_account_info: None,
                recovery: LocalRecoverySummary {
                    needs_attention: false,
                    missing_book_count: 0,
                    invalid_book_count: 0,
                    total_local_books: 0,
                    readable_local_books: 0,
                    has_legacy_evidence: false,
                    incomplete_run: None,
                    last_completed_recovery: None,
                },
                legacy_reset: None,
                error_code: None,
                disclosure_id: PROVIDER_MANAGED_DISCLOSURE_ID.to_string(),
            });
        }

        let evidence = self.get_local_evidence_cached(false)?;
        let mut inventory_err: Option<String> = None;
        let runs = match load_recovery_runs(&self.db) {
            Ok(r) => r,
            Err(err) => {
                inventory_err = Some(map_recovery_err_code(&err).to_string());
                Vec::new()
            }
        };

        let active_dest = match load_active_destination(&self.db) {
            Ok(opt) => opt.filter(|d| d.destination.provider == ICLOUD_PROVIDER_NAME),
            Err(_) => {
                if inventory_err.is_none() {
                    inventory_err = Some("recovery_failed".to_string());
                }
                None
            }
        };
        let paused_dest = if active_dest.is_none() {
            match self.load_latest_paused_icloud_destination() {
                Ok(opt) => opt,
                Err(_) => {
                    if inventory_err.is_none() {
                        inventory_err = Some("recovery_failed".to_string());
                    }
                    None
                }
            }
        } else {
            None
        };

        let active_dest_key = active_dest.as_ref().map(|d| &d.destination);
        let incomplete_run = self.find_incomplete_run_requiring_user(
            &evidence.incomplete_recovery_run_ids,
            &runs,
            active_dest_key,
        );
        let last_completed_recovery = runs
            .iter()
            .rev()
            .find(|r| {
                r.rollback_rel_dir.is_some()
                    && (r.phase == RecoveryRunPhase::Completed
                        || (r.phase == RecoveryRunPhase::Cancelled
                            && self.read_validated_disk_journal(&r.run_id).is_ok_and(|j| {
                                j.post_commit_db_fingerprint.is_some()
                            })))
            })
            .map(|r| CompletedRecoverySummary {
                run_id: r.run_id.clone(),
                scenario: r.scenario.as_str().to_string(),
                has_verified_backup: r.rollback_rel_dir.as_ref().is_some_and(|rel| {
                    self.local_dir.join(rel).join("manifest.json").is_file()
                }),
            });

        let has_legacy_evidence = evidence.has_legacy_icloud_setting
            || evidence.legacy_replay_state_rows > 0
            || evidence.legacy_tombstone_rows > 0
            || evidence.legacy_pending_publish_rows > 0
            || !evidence.missing_local_book_ids.is_empty();

        // Distinguish completed unchanged local recovery from new problems:
        // after a successful local copy-back with zero missing/invalid books
        // and no pending legacy publish rows, retaining the old `.icloud_setting`
        // file must NOT re-trigger the missing-books prompt on relaunch.
        let has_completed_recovery = runs.iter().any(|r| r.phase == RecoveryRunPhase::Completed);
        let has_missing_or_invalid = !evidence.missing_local_book_ids.is_empty()
            || !evidence.invalid_local_book_ids.is_empty();
        let needs_attention = incomplete_run.is_some()
            || (active_dest.is_none()
                && (has_missing_or_invalid
                    || evidence.legacy_pending_publish_rows > 0
                    || (!has_completed_recovery && evidence.needs_recovery_attention)));

        let recovery = LocalRecoverySummary {
            needs_attention,
            missing_book_count: evidence.missing_local_book_ids.len(),
            invalid_book_count: evidence.invalid_local_book_ids.len(),
            total_local_books: evidence.total_local_books,
            readable_local_books: evidence.readable_local_books,
            has_legacy_evidence,
            incomplete_run,
            last_completed_recovery,
        };

        let worker_status = self.sync_worker.status();
        let startup_err = self
            .startup_error_code
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if let Some(dest_rec) = active_dest {
            let dest = &dest_rec.destination;
            let isolation_err = match check_destination_isolation_on(&self.db.reader(), dest) {
                Ok(iso) if iso.safe => None,
                Ok(_) => Some("cross_destination_history_blocked".to_string()),
                Err(e) => Some(map_recovery_err_code(&e).to_string()),
            };
            let (
                pending_uploads,
                pending_downloads,
                pending_cover_downloads,
                failed_downloads,
                db_last_verified_at,
                has_low_space_download,
            ) = self.read_durable_destination_metrics(dest);

            let pending_pub_run = self.find_pending_publication_run_in_runs(&runs, dest);
            let has_pending_pub_run = pending_pub_run.is_some();
            let pending_pub_sibs = self
                .pending_pub_siblings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let pending_pub_err = self
                .pending_pub_pause_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let mut merged_sibling_ids: Vec<String> = worker_status.sibling_library_ids.clone();
            for s in pending_pub_sibs {
                if !merged_sibling_ids.contains(&s) {
                    merged_sibling_ids.push(s);
                }
            }
            let has_siblings = !merged_sibling_ids.is_empty();

            // Never fabricate a fictitious pending upload when uploads are
            // already settled and only sibling ambiguity or another pause
            // blocked `verified_complete`!
            let has_unresolved_stage = self.has_unresolved_stage_for(dest);
            let effective_pending_uploads = if has_pending_pub_run
                && pending_uploads == 0
                && !has_siblings
                && pending_pub_err.is_none()
                && (has_unresolved_stage
                    || pending_pub_run
                        .as_ref()
                        .is_some_and(|r| r.baseline_id.is_some()))
            {
                1
            } else {
                pending_uploads
            };

            let last_verified_sync_at =
                db_last_verified_at.or(worker_status.last_verified_sync_at);
            let effective_err = inventory_err
                .clone()
                .or_else(|| isolation_err.clone())
                .or_else(|| worker_status.last_error_code.clone())
                .or(pending_pub_err)
                .or(startup_err)
                .or_else(|| has_low_space_download.then(|| "low_disk_space".to_string()));

            let state = if inventory_err.is_some() || isolation_err.is_some() {
                "error"
            } else if has_siblings {
                "paused_siblings"
            } else if has_pending_pub_run && effective_err.is_none() {
                "pending_confirmation"
            } else {
                classify_connected_ui_state(
                    worker_status.state,
                    worker_status.verified_complete,
                    effective_err.as_deref(),
                    effective_pending_uploads,
                    pending_downloads,
                    has_siblings,
                    has_low_space_download,
                    last_verified_sync_at.is_some(),
                )
            };

            let can_offer_legacy_reset_action = matches!(
                state,
                "up_to_date" | "syncing" | "paused_low_space"
            );
            let verification_blocked = self.is_legacy_reset_verification_blocked(dest);

            let legacy_reset = self
                .recover_or_load_legacy_reset_origin(dest)
                .filter(|origin| !origin.is_terminal_hidden())
                .filter(|origin| {
                    let effective_status = if self.legacy_reset_in_progress.load(Ordering::Acquire)
                    {
                        "deleting"
                    } else if origin.status == "incomplete" && verification_blocked {
                        "verifying_upload"
                    } else {
                        origin.status.as_str()
                    };
                    match effective_status {
                        "deleting" | "completed" => true,
                        "verifying_upload" => state != "paused_verification",
                        // Hide ready/changed/incomplete reset eligibility whenever
                        // verification is lost or iCloud sync is paused/broken;
                        // persisted origin remains intact and reappears once
                        // sync recovers to a healthy verified state.
                        _ => can_offer_legacy_reset_action,
                    }
                })
                .map(|origin| {
                    let effective_status = if self.legacy_reset_in_progress.load(Ordering::Acquire)
                    {
                        "deleting".to_string()
                    } else if origin.status == "incomplete" && verification_blocked {
                        "verifying_upload".to_string()
                    } else {
                        origin.status.clone()
                    };
                    let uploaded_books = if effective_status == "verifying_upload" {
                        self.count_confirmed_local_books_on_dest(dest, evidence.total_local_books)
                    } else {
                        evidence.total_local_books
                    };
                    LegacyResetSummary {
                        status: effective_status,
                        uploaded_books,
                        total_books: evidence.total_local_books,
                        total_files: origin.total_files,
                        book_files: origin.book_files,
                        cover_files: origin.cover_files,
                        record_files: origin.record_files,
                        unreadable_files: origin.unreadable_files,
                        deleted_files: origin.deleted_files,
                        remaining_files: origin.remaining_files,
                        remaining_directories: origin.remaining_directories,
                        error_code: origin.error_code,
                    }
                });

            return Ok(LibrarySyncStatusSnapshot {
                platform_supported,
                controls_enabled: true,
                disabled_reason: None,
                state: state.to_string(),
                connected_library: Some(ConnectedLibrarySummary {
                    last_verified_sync_at,
                    pending_uploads: effective_pending_uploads,
                    pending_downloads,
                    pending_cover_downloads,
                    failed_downloads,
                    total_books: evidence.total_local_books,
                    available_offline_books: evidence.readable_local_books,
                }),
                paused_account_info: None,
                recovery,
                legacy_reset,
                error_code: effective_err,
                disclosure_id: PROVIDER_MANAGED_DISCLOSURE_ID.to_string(),
            });
        }

        if let Some(paused) = paused_dest {
            let (pending_uploads, pending_downloads, pending_cover_downloads, failed_downloads, db_last_verified_at, _) =
                self.read_durable_destination_metrics(&paused.destination);
            let has_unresolved_stage = self.has_unresolved_stage_for(&paused.destination);

            let requires_fresh_setup = inventory_err.is_some()
                || self.destination_has_unfinished_cancelled_setup_in_runs(&runs, &paused.destination);

            let (state, paused_info, err_code) = match paused.status {
                DestinationStatus::PausedAccountMismatch => {
                    let reason = if paused.pause_reason.as_deref().is_some_and(|r| {
                        let lower = r.to_ascii_lowercase();
                        lower.contains("signed out")
                            || lower.contains("signed_out")
                            || lower.contains("none")
                    }) {
                        "signed_out"
                    } else {
                        "account_changed"
                    };
                    (
                        if inventory_err.is_some() {
                            "error".to_string()
                        } else {
                            "paused_account_mismatch".to_string()
                        },
                        Some(PausedAccountSummary {
                            pending_upload_count: pending_uploads,
                            has_unresolved_stage,
                            reason: reason.to_string(),
                            requires_fresh_setup,
                        }),
                        inventory_err.clone().or_else(|| {
                            Some(if reason == "signed_out" {
                                "account_signed_out".to_string()
                            } else {
                                "account_mismatch".to_string()
                            })
                        }),
                    )
                }
                DestinationStatus::PausedUnsupported => (
                    if inventory_err.is_some() {
                        "error".to_string()
                    } else {
                        "paused_unsupported".to_string()
                    },
                    None,
                    inventory_err
                        .clone()
                        .or_else(|| Some("remote_format_unsupported".to_string())),
                ),
                _ => (
                    if inventory_err.is_some() {
                        "error".to_string()
                    } else {
                        "off".to_string()
                    },
                    None,
                    inventory_err.clone().or(startup_err),
                ),
            };

            return Ok(LibrarySyncStatusSnapshot {
                platform_supported,
                controls_enabled: true,
                disabled_reason: None,
                state,
                connected_library: Some(ConnectedLibrarySummary {
                    last_verified_sync_at: db_last_verified_at,
                    pending_uploads,
                    pending_downloads,
                    pending_cover_downloads,
                    failed_downloads,
                    total_books: evidence.total_local_books,
                    available_offline_books: evidence.readable_local_books,
                }),
                paused_account_info: paused_info,
                recovery,
                legacy_reset: None,
                error_code: err_code,
                disclosure_id: PROVIDER_MANAGED_DISCLOSURE_ID.to_string(),
            });
        }

        Ok(LibrarySyncStatusSnapshot {
            platform_supported,
            controls_enabled: true,
            disabled_reason: None,
            state: if inventory_err.is_some() {
                "error".to_string()
            } else {
                "off".to_string()
            },
            connected_library: None,
            paused_account_info: None,
            recovery,
            legacy_reset: None,
            error_code: inventory_err.or(startup_err),
            disclosure_id: PROVIDER_MANAGED_DISCLOSURE_ID.to_string(),
        })
    }

    fn find_incomplete_run_requiring_user(
        &self,
        incomplete_ids: &[String],
        db_runs: &[RecoveryRunRecord],
        active_dest: Option<&DestinationKey>,
    ) -> Option<IncompleteRecoveryRunSummary> {
        for run_id in incomplete_ids {
            if validate_canonical_run_id(run_id).is_err() {
                continue;
            }
            // An interrupted `RollingBack` disk journal ALWAYS takes precedence
            // over any still-present DB row!
            let disk_journal = self.read_validated_disk_journal(run_id).ok();
            if let Some(ref journal) = disk_journal {
                if journal.phase == RecoveryRunPhase::RollingBack {
                    return Some(IncompleteRecoveryRunSummary {
                        run_id: journal.run_id.clone(),
                        scenario: journal.scenario.as_str().to_string(),
                        phase: journal.phase.as_str().to_string(),
                        can_resume: true,
                        can_rollback: journal.rollback_rel_dir.is_some(),
                        can_cancel: false,
                    });
                }
            }
            let pending_pub_err = self
                .pending_pub_pause_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let owned_by_status_card = pending_pub_err.is_none()
                || pending_pub_err.as_deref() == Some("ambiguous_sibling_libraries");
            if let Some(rec) = db_runs.iter().find(|r| &r.run_id == run_id) {
                // Hide an active destination's `Publishing` run when it is
                // owned by the connected status or sibling-pause card so a
                // sibling-blocked user gets only the honest `paused_siblings`
                // card with Retry + Disconnect instead of a misleading
                // "Finish recovering your library" / Resume loop. Always
                // surface `DbCommitted` or genuinely errored `Publishing` runs
                // (e.g. failed first PUT) so the user gets explicit Resume +
                // Restore backup actions!
                let is_status_owned_active_pending_pub = !rec.scenario.is_local_only()
                    && rec.phase == RecoveryRunPhase::Publishing
                    && rec.last_error.is_none()
                    && owned_by_status_card
                    && active_dest.is_some_and(|ad| {
                        rec.provider.as_deref() == Some(ad.provider.as_str())
                            && rec.account_id.as_deref() == Some(ad.account_id.as_str())
                            && rec.library_id.as_deref() == Some(ad.library_id.as_str())
                    });
                if is_status_owned_active_pending_pub {
                    continue;
                }
                return Some(IncompleteRecoveryRunSummary {
                    run_id: rec.run_id.clone(),
                    scenario: rec.scenario.as_str().to_string(),
                    phase: rec.phase.as_str().to_string(),
                    can_resume: true,
                    can_rollback: rec.rollback_rel_dir.is_some(),
                    can_cancel: matches!(
                        rec.phase,
                        RecoveryRunPhase::Staging
                            | RecoveryRunPhase::RollbackVerified
                            | RecoveryRunPhase::ApplyingFiles
                    ),
                });
            }
            if let Some(journal) = disk_journal {
                if !matches!(
                    journal.phase,
                    RecoveryRunPhase::Completed
                        | RecoveryRunPhase::Cancelled
                        | RecoveryRunPhase::RolledBack
                ) {
                    return Some(IncompleteRecoveryRunSummary {
                        run_id: journal.run_id,
                        scenario: journal.scenario.as_str().to_string(),
                        phase: journal.phase.as_str().to_string(),
                        can_resume: true,
                        can_rollback: journal.rollback_rel_dir.is_some(),
                        can_cancel: matches!(
                            journal.phase,
                            RecoveryRunPhase::Staging
                                | RecoveryRunPhase::RollbackVerified
                                | RecoveryRunPhase::ApplyingFiles
                        ),
                    });
                }
            }
        }
        None
    }

    fn read_validated_disk_journal(
        &self,
        run_id: &str,
    ) -> AppResult<crate::sync::recovery::RecoveryJournal> {
        validate_canonical_run_id(run_id).map_err(|_| sync_err("invalid_recovery_run"))?;
        let runs_root = self.local_dir.join(".sync-recovery/runs");
        let root_meta = std::fs::symlink_metadata(&runs_root)
            .map_err(|_| sync_err("invalid_recovery_run"))?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(sync_err("invalid_recovery_run"));
        }
        let canon_root =
            std::fs::canonicalize(&runs_root).map_err(|_| sync_err("invalid_recovery_run"))?;
        let run_dir = runs_root.join(run_id);
        let run_meta =
            std::fs::symlink_metadata(&run_dir).map_err(|_| sync_err("invalid_recovery_run"))?;
        if run_meta.file_type().is_symlink() || !run_meta.is_dir() {
            return Err(sync_err("invalid_recovery_run"));
        }
        let canon_run =
            std::fs::canonicalize(&run_dir).map_err(|_| sync_err("invalid_recovery_run"))?;
        if !canon_run.starts_with(&canon_root) || canon_run == canon_root {
            return Err(sync_err("invalid_recovery_run"));
        }
        let journal_path = run_dir.join("journal.json");
        let j_meta = std::fs::symlink_metadata(&journal_path)
            .map_err(|_| sync_err("invalid_recovery_run"))?;
        if j_meta.file_type().is_symlink() || !j_meta.is_file() {
            return Err(sync_err("invalid_recovery_run"));
        }
        let bytes = std::fs::read(&journal_path).map_err(|_| sync_err("invalid_recovery_run"))?;
        let journal: crate::sync::recovery::RecoveryJournal =
            serde_json::from_slice(&bytes).map_err(|_| sync_err("invalid_recovery_run"))?;
        if journal.run_id != run_id {
            return Err(sync_err("invalid_recovery_run"));
        }
        Ok(journal)
    }

    fn validate_recovery_run_for_action(
        &self,
        run_id: &str,
        action: RecoveryActionKind,
    ) -> AppResult<(Option<RecoveryRunRecord>, RecoveryRunPhase)> {
        validate_canonical_run_id(run_id).map_err(|_| sync_err("invalid_recovery_run"))?;
        let runs = load_recovery_runs(&self.db)
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        let db_rec = runs.into_iter().find(|r| r.run_id == run_id);
        let journal = self.read_validated_disk_journal(run_id)?;
        let effective_phase = if journal.phase == RecoveryRunPhase::RollingBack {
            RecoveryRunPhase::RollingBack
        } else {
            db_rec.as_ref().map(|r| r.phase).unwrap_or(journal.phase)
        };

        match action {
            RecoveryActionKind::Resume => {
                if matches!(
                    effective_phase,
                    RecoveryRunPhase::Completed
                        | RecoveryRunPhase::Cancelled
                        | RecoveryRunPhase::RolledBack
                ) {
                    return Err(sync_err("invalid_recovery_run"));
                }
            }
            RecoveryActionKind::Cancel => {
                if !matches!(
                    effective_phase,
                    RecoveryRunPhase::Staging
                        | RecoveryRunPhase::RollbackVerified
                        | RecoveryRunPhase::ApplyingFiles
                ) {
                    return Err(sync_err("invalid_recovery_run"));
                }
            }
            RecoveryActionKind::Rollback => {
                // Only reject already-`RolledBack` upfront. For a fresh
                // rollback (`effective_phase != RollingBack`), run the
                // read-only precheck BEFORE stopping any healthy active worker.
                // For an ALREADY-interrupted `RollingBack` journal, skip the
                // read-only precheck so `rollback_recovery_run` can reset a
                // stale `BeforeDbRestore` journal back to its pre-rollback
                // phase instead of wedging sync permanently!
                if effective_phase == RecoveryRunPhase::RolledBack {
                    return Err(sync_err("invalid_recovery_run"));
                }
                if effective_phase != RecoveryRunPhase::RollingBack {
                    precheck_rollback_eligibility(&self.db, run_id)
                        .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
                }
            }
        }

        Ok((db_rec, effective_phase))
    }

    fn load_latest_paused_icloud_destination(&self) -> AppResult<Option<DestinationRecord>> {
        struct PausedDestRow {
            provider: String,
            account_id: String,
            lib_raw: String,
            epoch: i64,
            status_raw: String,
            is_active: i64,
            mode: String,
            pause_reason: Option<String>,
            updated_at: i64,
        }
        let conn = self.db.reader();
        let row_opt = conn
            .query_row(
                "SELECT provider, account_id, library_id, binding_epoch, status, is_active,
                        protection_mode, pause_reason, updated_at
                 FROM sync_destinations
                 WHERE provider = ?1
                   AND status IN ('paused_account_mismatch', 'paused_unsupported')
                 ORDER BY updated_at DESC
                 LIMIT 1",
                params![ICLOUD_PROVIDER_NAME],
                |r| {
                    Ok(PausedDestRow {
                        provider: r.get(0)?,
                        account_id: r.get(1)?,
                        lib_raw: r.get(2)?,
                        epoch: r.get(3)?,
                        status_raw: r.get(4)?,
                        is_active: r.get(5)?,
                        mode: r.get(6)?,
                        pause_reason: r.get(7)?,
                        updated_at: r.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(|_| sync_err("recovery_failed"))?;
        let Some(row) = row_opt else {
            return Ok(None);
        };
        let library_id =
            LibraryId::parse(&row.lib_raw).map_err(|_| sync_err("recovery_failed"))?;
        let destination = DestinationKey::new(row.provider, row.account_id, library_id)
            .map_err(|_| sync_err("recovery_failed"))?;
        let status =
            DestinationStatus::parse(&row.status_raw).map_err(|_| sync_err("recovery_failed"))?;
        let binding_epoch =
            u64::try_from(row.epoch).map_err(|_| sync_err("recovery_failed"))?;
        Ok(Some(DestinationRecord {
            destination,
            binding_epoch,
            status,
            is_active: row.is_active != 0,
            protection_mode: row.mode,
            pause_reason: row.pause_reason,
            updated_at: row.updated_at,
        }))
    }

    fn has_unresolved_stage_for(&self, dest: &DestinationKey) -> bool {
        let conn = self.db.reader();
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sync_staged_generations
                WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
            )",
            params![dest.provider, dest.account_id, dest.library_id.as_str()],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }

    fn read_durable_destination_metrics(
        &self,
        dest: &DestinationKey,
    ) -> (usize, usize, usize, Vec<FailedBookDownloadItem>, Option<i64>, bool) {
        let conn = self.db.reader();
        let unconfirmed_staged: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_staged_objects
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                   AND upload_state != 'confirmed'",
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let dirty_entities: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT domain || ':' || entity_id || ':' || secondary_id)
                 FROM sync_dirty_revisions",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let staged_revisions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_staged_revisions
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let pending_uploads = if unconfirmed_staged > 0 {
            let extra = (dirty_entities - staged_revisions).max(0);
            usize::try_from(unconfirmed_staged + extra).unwrap_or(0)
        } else {
            usize::try_from(dirty_entities).unwrap_or(0)
        };

        let last_verified_sync_at: Option<i64> = conn
            .query_row(
                "SELECT last_verified_sync_at FROM sync_reconcile_state
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten();

        let book_titles: HashMap<String, String> = conn
            .prepare("SELECT id, title FROM books")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();
        drop(conn);

        let queue = load_download_queue(&self.db, dest).unwrap_or_default();
        let mut pending_downloads = 0usize;
        let mut pending_cover_downloads = 0usize;
        let mut failed_downloads = Vec::new();
        let mut has_low_space_download = false;

        for entry in queue {
            if entry.status == DownloadStatus::Cancelled {
                continue;
            }
            match entry.asset_kind {
                AssetKind::BookFile => {
                    pending_downloads += 1;
                    if entry.status == DownloadStatus::Failed {
                        let err_raw = entry.last_error.as_deref().unwrap_or("");
                        let err_lower = err_raw.to_ascii_lowercase();
                        if err_lower.contains("low_disk_space") || err_lower.contains("enospc") {
                            has_low_space_download = true;
                        }
                        let code = classify_download_error_code(&err_lower);
                        let title = book_titles
                            .get(&entry.book_id)
                            .cloned()
                            .unwrap_or_else(|| entry.book_id.clone());
                        failed_downloads.push(FailedBookDownloadItem {
                            book_id: entry.book_id,
                            title,
                            error_code: code.to_string(),
                        });
                    }
                }
                AssetKind::Cover => {
                    pending_cover_downloads += 1;
                }
            }
        }

        (
            pending_uploads,
            pending_downloads,
            pending_cover_downloads,
            failed_downloads,
            last_verified_sync_at,
            has_low_space_download,
        )
    }

    // -------------------------------------------------------------------------
    // 2. Explicit Read-Only Inspection ("Check iCloud…")
    // -------------------------------------------------------------------------

    pub fn check_icloud(
        &self,
        mode: Option<String>,
        target_library_id: Option<String>,
        materialize_evicted: bool,
    ) -> AppResult<CheckIcloudResult> {
        let backend = self.require_enabled_backend()?;
        // Never run a read-only container resolution on the same native backend
        // while an active non-paused worker is running (resolving resets native
        // authorization / gathering readiness).
        if self.sync_worker.is_active()
            && self.sync_worker.status().state != WorkerState::PausedAccountMismatch
        {
            return Err(sync_err("worker_already_active"));
        }
        let op_guard = self.try_begin_exclusive_op()?;
        let cancel = Arc::clone(&op_guard.cancel_flag);
        let is_dev = self.resolve_is_dev_flag(&backend);

        // STRICTLY READ-ONLY container resolution + bounded gathering!
        let ro_consent = IcloudConsent::read_only_discovery();
        let resolved = self.resolve_and_gather(backend.as_ref(), is_dev, &ro_consent, &cancel)?;

        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        let live_token = backend
            .current_account_token()
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?
            .ok_or_else(|| sync_err("account_signed_out"))?;

        let mode_str = mode.as_deref().unwrap_or("auto");

        // Check if an existing `paused_account_mismatch` destination exists.
        let mut account_switch_from: Option<DestinationKey> = None;
        if let Some(paused) = self.load_latest_paused_icloud_destination()? {
            if paused.status == DestinationStatus::PausedAccountMismatch {
                let same_account = load_bound_account_token(
                    &self.secrets,
                    backend.as_ref(),
                    &paused.destination.account_id,
                )
                .ok()
                .is_some_and(|bound| live_token.token_equals(bound.as_ref()));

                if same_account {
                    let inspector = ReadOnlyIcloudInspector::new(
                        Arc::clone(&backend),
                        resolved,
                        Arc::clone(&live_token),
                        Arc::clone(&cancel),
                        DEFAULT_MIN_FREE_SPACE_BYTES,
                    )
                    .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
                    let discovery = inspector
                        .discover_container(DEFAULT_PROBE_TIMEOUT)
                        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
                    if !discovery.listing_complete {
                        return Err(sync_err("incomplete_discovery"));
                    }
                    if discovery.v2_libraries.len() > 1 {
                        if target_library_id.is_some() {
                            return Err(sync_err("ambiguous_sibling_libraries"));
                        }
                        let evidence = self.get_local_evidence_cached(true)?;
                        return Ok(CheckIcloudResult {
                            outcome: "multiple_libraries".to_string(),
                            inspection_handle: String::new(),
                            has_legacy_files: discovery.has_legacy_files,
                            legacy_book_count: discovery.legacy_book_count,
                            missing_local_book_count: evidence.missing_local_book_ids.len(),
                            can_start_fresh: false,
                            preview: None,
                        });
                    }
                    if target_library_id.is_some() {
                        return Err(sync_err("invalid_library_id"));
                    }
                    // Never offer `same_account_resumable` if the latest setup
                    // for this paused destination was cancelled before
                    // completing initial baseline/publication — require explicit
                    // confirmed Disconnect + fresh preview & approval instead of
                    // returning an unusable same-account switch preview!
                    if self.destination_has_unfinished_cancelled_setup(&paused.destination)? {
                        return Ok(CheckIcloudResult {
                            outcome: "reapproval_required".to_string(),
                            inspection_handle: String::new(),
                            has_legacy_files: discovery.has_legacy_files,
                            legacy_book_count: discovery.legacy_book_count,
                            missing_local_book_count: 0,
                            can_start_fresh: false,
                            preview: None,
                        });
                    }
                    if discovery.v2_libraries.len() == 1
                        && discovery.v2_libraries[0].library_id != paused.destination.library_id
                    {
                        return Err(sync_err("remote_library_missing"));
                    }
                    if discovery.v2_libraries.is_empty()
                        && self.destination_was_previously_established(&paused.destination)?
                    {
                        return Err(sync_err("remote_library_missing"));
                    }
                    let handle = self.store_inspection(
                        &op_guard,
                        StoredInspection {
                            observed_token: Arc::clone(&live_token),
                            opaque_account_id: paused.destination.account_id.clone(),
                            v2_libraries: discovery.v2_libraries,
                            has_legacy_files: discovery.has_legacy_files,
                            account_switch_from: None,
                        },
                    )?;
                    return Ok(CheckIcloudResult {
                        outcome: "same_account_resumable".to_string(),
                        inspection_handle: handle,
                        has_legacy_files: false,
                        legacy_book_count: 0,
                        missing_local_book_count: 0,
                        can_start_fresh: false,
                        preview: None,
                    });
                } else if mode_str != "account_switch" {
                    if target_library_id.is_some() {
                        return Err(sync_err("invalid_library_id"));
                    }
                    let handle = self.store_inspection(
                        &op_guard,
                        StoredInspection {
                            observed_token: Arc::clone(&live_token),
                            opaque_account_id: self.resolve_opaque_account_id_read_only(
                                backend.as_ref(),
                                live_token.as_ref(),
                            ),
                            v2_libraries: Vec::new(),
                            has_legacy_files: false,
                            account_switch_from: Some(paused.destination.clone()),
                        },
                    )?;
                    return Ok(CheckIcloudResult {
                        outcome: "account_switch_confirmation_needed".to_string(),
                        inspection_handle: handle,
                        has_legacy_files: false,
                        legacy_book_count: 0,
                        missing_local_book_count: 0,
                        can_start_fresh: false,
                        preview: None,
                    });
                } else {
                    account_switch_from = Some(paused.destination);
                }
            }
        }

        let inspector = ReadOnlyIcloudInspector::new(
            Arc::clone(&backend),
            resolved,
            Arc::clone(&live_token),
            Arc::clone(&cancel),
            DEFAULT_MIN_FREE_SPACE_BYTES,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let discovery = inspector
            .discover_container(DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        // NEVER infer empty from unavailable or incomplete listing!
        if !discovery.listing_complete {
            return Err(sync_err("incomplete_discovery"));
        }

        let evidence = self.get_local_evidence_cached(true)?;
        let opaque_account_id =
            self.resolve_opaque_account_id_read_only(backend.as_ref(), live_token.as_ref());

        // Enforce one iCloud library per Apple Account: discovering more than
        // one v2 library ALWAYS blocks first connection, even if a caller tries
        // to supply an explicit `targetLibraryId`. Never store a usable
        // inspection handle or expose library IDs/codes.
        if discovery.v2_libraries.len() > 1 {
            if target_library_id.is_some() {
                return Err(sync_err("ambiguous_sibling_libraries"));
            }
            return Ok(CheckIcloudResult {
                outcome: "multiple_libraries".to_string(),
                inspection_handle: String::new(),
                has_legacy_files: discovery.has_legacy_files,
                legacy_book_count: discovery.legacy_book_count,
                missing_local_book_count: evidence.missing_local_book_ids.len(),
                can_start_fresh: false,
                preview: None,
            });
        }

        // Untrusted caller-supplied target library IDs are NEVER accepted.
        if target_library_id.is_some() {
            return Err(sync_err("invalid_library_id"));
        }

        let inspection_handle = self.store_inspection(
            &op_guard,
            StoredInspection {
                observed_token: Arc::clone(&live_token),
                opaque_account_id: opaque_account_id.clone(),
                v2_libraries: discovery.v2_libraries.clone(),
                has_legacy_files: discovery.has_legacy_files,
                account_switch_from: account_switch_from.clone(),
            },
        )?;

        // Whenever legacy files exist with NO v2 library yet (even on a brand-new
        // clean Mac with zero local books!), offer recovery mode explicitly instead
        // of silently falling into EmptyDestination!
        if discovery.has_legacy_files && discovery.v2_libraries.is_empty() {
            let can_start_fresh = self
                .resolve_fresh_start_library_id(&opaque_account_id)
                .is_ok();
            return Ok(CheckIcloudResult {
                outcome: "choose_recovery_mode".to_string(),
                inspection_handle,
                has_legacy_files: discovery.has_legacy_files,
                legacy_book_count: discovery.legacy_book_count,
                missing_local_book_count: evidence.missing_local_book_ids.len(),
                can_start_fresh,
                preview: None,
            });
        }

        // If BOTH legacy files AND a sole existing v2 library exist and user
        // asked for recovery_only, still offer the choice between copy-back and sync.
        if discovery.has_legacy_files && mode_str == "recovery_only" {
            return Ok(CheckIcloudResult {
                outcome: "choose_recovery_mode".to_string(),
                inspection_handle,
                has_legacy_files: discovery.has_legacy_files,
                legacy_book_count: discovery.legacy_book_count,
                missing_local_book_count: evidence.missing_local_book_ids.len(),
                can_start_fresh: false,
                preview: None,
            });
        }

        let (scenario, chosen_lib_id) = if let Some(single) = discovery.v2_libraries.first() {
            (RecoveryScenario::JoinExistingV2, Some(single.library_id.clone()))
        } else {
            let resolved_lib = self.resolve_empty_discovery_library_id(&opaque_account_id)?;
            (RecoveryScenario::EmptyDestination, Some(resolved_lib))
        };

        let discovered_v2_ids: BTreeSet<String> = discovery
            .v2_libraries
            .iter()
            .map(|l| l.library_id.as_str().to_string())
            .collect();

        let preview = self.build_preview_with_inspector(
            &op_guard,
            &inspector,
            scenario,
            &opaque_account_id,
            chosen_lib_id,
            None,
            account_switch_from,
            materialize_evicted,
            discovered_v2_ids,
            discovery.has_legacy_files,
        )?;

        Ok(CheckIcloudResult {
            outcome: "preview_ready".to_string(),
            inspection_handle,
            has_legacy_files: discovery.has_legacy_files,
            legacy_book_count: discovery.legacy_book_count,
            missing_local_book_count: evidence.missing_local_book_ids.len(),
            can_start_fresh: false,
            preview: Some(preview),
        })
    }

    // -------------------------------------------------------------------------
    // 3. Explicit Read-Only Preview for Specific Scenario / Retry
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn preview_sync(
        &self,
        scenario_raw: &str,
        inspection_handle: Option<String>,
        target_library_id: Option<String>,
        explicit_baseline_id: Option<String>,
        account_switch_approved: bool,
        materialize_evicted: bool,
    ) -> AppResult<SyncPreviewView> {
        let backend = self.require_enabled_backend()?;
        if self.sync_worker.is_active()
            && self.sync_worker.status().state != WorkerState::PausedAccountMismatch
        {
            return Err(sync_err("worker_already_active"));
        }
        let op_guard = self.try_begin_exclusive_op()?;
        let cancel = Arc::clone(&op_guard.cancel_flag);
        let is_dev = self.resolve_is_dev_flag(&backend);

        let scenario =
            RecoveryScenario::parse(scenario_raw).map_err(|_| sync_err("invalid_scenario"))?;

        // Validate caller-supplied inspection handle strictly: unknown or
        // cancelled handles MUST fail closed (never silently fall back to fresh!).
        let stored_insp = match inspection_handle.as_deref() {
            Some(h) => {
                let guard = self.inspections.lock().unwrap_or_else(|e| e.into_inner());
                let s = guard.get(h).ok_or_else(|| sync_err("stale_preview"))?;
                Some((
                    Arc::clone(&s.observed_token),
                    s.opaque_account_id.clone(),
                    s.v2_libraries.clone(),
                    s.has_legacy_files,
                    s.account_switch_from.clone(),
                ))
            }
            None => None,
        };

        let ro_consent = IcloudConsent::read_only_discovery();
        let resolved = self.resolve_and_gather(backend.as_ref(), is_dev, &ro_consent, &cancel)?;

        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        let live_token = backend
            .current_account_token()
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?
            .ok_or_else(|| sync_err("account_signed_out"))?;

        let (opaque_account_id, pinned_libs, pinned_has_legacy, mut account_switch_from) =
            match stored_insp {
                Some((tok, acct_id, libs, has_legacy, switch_from)) => {
                    if !live_token.token_equals(tok.as_ref()) {
                        return Err(sync_err("account_mismatch"));
                    }
                    (acct_id, Some(libs), Some(has_legacy), switch_from)
                }
                None => {
                    let acct_id = self
                        .resolve_opaque_account_id_read_only(backend.as_ref(), live_token.as_ref());
                    (acct_id, None, None, None)
                }
            };

        if account_switch_from.is_none() && account_switch_approved {
            if let Some(paused) = self.load_latest_paused_icloud_destination()? {
                if paused.status == DestinationStatus::PausedAccountMismatch {
                    account_switch_from = Some(paused.destination);
                }
            }
        }
        if !account_switch_approved {
            account_switch_from = None;
        }

        let inspector = ReadOnlyIcloudInspector::new(
            Arc::clone(&backend),
            resolved,
            Arc::clone(&live_token),
            Arc::clone(&cancel),
            DEFAULT_MIN_FREE_SPACE_BYTES,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let discovery = inspector
            .discover_container(DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if !discovery.listing_complete {
            return Err(sync_err("incomplete_discovery"));
        }

        // Enforce one iCloud library per Apple Account on EVERY non-local sync
        // route, rejecting ambiguous discovery even if a caller specifies an ID.
        if !scenario.is_local_only() && discovery.v2_libraries.len() > 1 {
            return Err(sync_err("ambiguous_sibling_libraries"));
        }
        if target_library_id.is_some() {
            return Err(sync_err("invalid_library_id"));
        }

        let discovered_v2_ids: BTreeSet<String> = discovery
            .v2_libraries
            .iter()
            .map(|l| l.library_id.as_str().to_string())
            .collect();

        // If previewing from an inspection handle, verify the discovered
        // library set and legacy evidence haven't drifted since inspection!
        if let Some(ref expected_libs) = pinned_libs {
            let expected_ids: BTreeSet<String> = expected_libs
                .iter()
                .map(|l| l.library_id.as_str().to_string())
                .collect();
            if expected_ids != discovered_v2_ids
                || pinned_has_legacy.is_some_and(|h| h != discovery.has_legacy_files)
            {
                return Err(sync_err("stale_preview"));
            }
        }

        let chosen_lib_id = match scenario {
            RecoveryScenario::LegacyLocalCopyBack => None,
            RecoveryScenario::EmptyDestination => {
                if !discovery.v2_libraries.is_empty() || discovery.has_legacy_files {
                    return Err(sync_err("destination_not_empty"));
                }
                Some(self.resolve_empty_discovery_library_id(&opaque_account_id)?)
            }
            RecoveryScenario::FreshStartFromMac => {
                if !discovery.v2_libraries.is_empty() {
                    return Err(sync_err("destination_not_empty"));
                }
                if !discovery.has_legacy_files {
                    return Err(sync_err("stale_preview"));
                }
                Some(self.resolve_fresh_start_library_id(&opaque_account_id)?)
            }
            RecoveryScenario::JoinExistingV2 => {
                if let Some(single) = discovery.v2_libraries.first() {
                    Some(single.library_id.clone())
                } else {
                    return Err(sync_err("remote_library_missing"));
                }
            }
            RecoveryScenario::LegacyMigrateToV2 => {
                if let Some(single) = discovery.v2_libraries.first() {
                    Some(single.library_id.clone())
                } else {
                    Some(self.resolve_empty_discovery_library_id(&opaque_account_id)?)
                }
            }
        };

        let explicit_baseline = match explicit_baseline_id {
            Some(ref raw) => {
                Some(Sha256Digest::parse_canonical(raw).map_err(|_| sync_err("invalid_baseline"))?)
            }
            None => None,
        };

        self.build_preview_with_inspector(
            &op_guard,
            &inspector,
            scenario,
            &opaque_account_id,
            chosen_lib_id,
            explicit_baseline,
            account_switch_from,
            materialize_evicted,
            discovered_v2_ids,
            discovery.has_legacy_files,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_preview_with_inspector(
        &self,
        op_guard: &ExclusiveOpGuard,
        inspector: &ReadOnlyIcloudInspector<SyncBackend>,
        scenario: RecoveryScenario,
        opaque_account_id: &str,
        library_id: Option<LibraryId>,
        explicit_baseline_selection: Option<Sha256Digest>,
        account_switch_from: Option<DestinationKey>,
        materialize_evicted: bool,
        discovered_v2_library_ids: BTreeSet<String>,
        discovered_has_legacy_files: bool,
    ) -> AppResult<SyncPreviewView> {
        let destination = if scenario.is_local_only() {
            None
        } else {
            let lib = library_id.ok_or_else(|| sync_err("invalid_library_id"))?;
            Some(
                DestinationKey::new(ICLOUD_PROVIDER_NAME, opaque_account_id, lib)
                    .map_err(|_| sync_err("invalid_destination"))?,
            )
        };

        let request = PreviewRequest {
            scenario,
            destination: destination.clone(),
            observed_account_id: (!scenario.is_local_only())
                .then(|| opaque_account_id.to_string()),
            protection_mode: if scenario.is_local_only() {
                ProtectionMode::UnencryptedTestDraft
            } else {
                ProtectionMode::ProviderManaged
            },
            runtime_mode: if scenario.is_local_only() {
                PublicationRuntimeMode::OfflineSimulator
            } else {
                PublicationRuntimeMode::Production
            },
            explicit_baseline_selection,
        };

        let uses_legacy_source = matches!(
            scenario,
            RecoveryScenario::LegacyLocalCopyBack | RecoveryScenario::LegacyMigrateToV2
        );
        // For normal v2 join when legacy files are also present, pass legacy
        // source strictly for read-only subsequent-legacy-write detection
        // (planner NEVER merges legacy books on JoinExistingV2!).
        let audit_legacy_source =
            scenario == RecoveryScenario::JoinExistingV2 && discovered_has_legacy_files;
        let legacy_src = (uses_legacy_source || audit_legacy_source)
            .then(|| inspector.legacy_source(materialize_evicted));
        let ro_provider = destination
            .as_ref()
            .map(|d| inspector.read_only_provider(d.library_id.clone(), materialize_evicted));

        let preview = preview_recovery_with_account_switch(
            &self.db,
            &request,
            legacy_src
                .as_ref()
                .map(|s| s as &dyn crate::sync::recovery::LegacySource),
            ro_provider.as_ref(),
            account_switch_from.as_ref(),
        )
        .map_err(|e| sync_err(map_recovery_err_code(&e)))?;

        let allowed_decisions: BTreeMap<String, Vec<ConflictDecisionChoice>> = preview
            .conflicts
            .iter()
            .filter(|c| c.requires_decision)
            .map(|c| (c.conflict_id.clone(), c.allowed_choices.clone()))
            .collect();

        let unverified_existing_v2 = scenario == RecoveryScenario::LegacyMigrateToV2
            && !discovered_v2_library_ids.is_empty()
            && preview.remote_writer_ids.is_empty()
            && (preview.will_publish_new_baseline
                || preview.established_or_joined_baseline_id.is_none())
            && destination.as_ref().is_some_and(|d| {
                !self
                    .is_proven_interrupted_initial_setup(&d.account_id, &d.library_id)
                    .unwrap_or(false)
            });

        let preview_handle = format!("prev-{}", Uuid::new_v4());
        let mut view = self.format_preview_view(
            &preview_handle,
            &preview,
            account_switch_from.is_some(),
        );
        if unverified_existing_v2 {
            view.can_commit = false;
            if !view.blockers.iter().any(|b| {
                matches!(
                    b.code.as_str(),
                    "incomplete_remote_migration"
                        | "incomplete_discovery"
                        | "evicted_metadata_waiting"
                )
            }) {
                view.blockers.push(PreviewBlockerItem {
                    code: "incomplete_remote_migration".to_string(),
                    affected_items: Vec::new(),
                    candidate_ids: Vec::new(),
                    retryable: true,
                });
            }
        }

        let fresh_start_legacy_fingerprint = if scenario == RecoveryScenario::FreshStartFromMac {
            Some(compute_legacy_listing_fingerprint(inspector)?)
        } else {
            None
        };

        self.store_preview(
            op_guard,
            preview_handle,
            StoredPreview {
                request,
                preview_fingerprint: preview.preview_fingerprint,
                observed_token: Arc::clone(inspector.observed_token()),
                account_switch_from,
                allowed_decisions,
                uses_legacy_source,
                audit_legacy_source,
                discovered_v2_library_ids,
                discovered_has_legacy_files,
                fresh_start_legacy_fingerprint,
                blocked_unverified_existing_v2: unverified_existing_v2,
            },
        )?;

        Ok(view)
    }

    fn format_preview_view(
        &self,
        preview_handle: &str,
        preview: &RecoveryPreview,
        account_switch_notice: bool,
    ) -> SyncPreviewView {
        let evidence = self.get_local_evidence_cached(true).ok();
        let entity_lookup = self.load_local_entity_lookup();
        let local_book_meta = &entity_lookup.books;

        // Compute exact set-based local/remote/overlap counts and planned
        // transfer counts (no zero-overlap bug on conflicts, no double counting!).
        let local_books = preview.local_book_ids.len();
        let remote_or_source_books = preview.source_or_remote_book_ids.len();
        let in_both = preview
            .local_book_ids
            .intersection(&preview.source_or_remote_book_ids)
            .count();
        let total_books_after = if !preview.projected_preview.books.is_empty() {
            preview.projected_preview.books.len()
        } else {
            let mut union: BTreeSet<&str> = preview
                .local_book_ids
                .iter()
                .map(String::as_str)
                .collect();
            union.extend(preview.source_or_remote_book_ids.iter().map(String::as_str));
            for del in &preview.suppressed_deleted_book_ids {
                union.remove(del.as_str());
            }
            union.len()
        };
        let readable_local_books = if preview.scenario == RecoveryScenario::FreshStartFromMac {
            preview.counts.verified_local_books
        } else {
            evidence
                .as_ref()
                .map(|e| e.readable_local_books)
                .unwrap_or(0)
        };
        let missing_local_books = evidence
            .as_ref()
            .map(|e| e.missing_local_book_ids.len())
            .unwrap_or(0);

        let mut download_book_ids: BTreeSet<String> =
            preview.books_to_add_locally.iter().cloned().collect();
        for copy in &preview.planned_asset_copies {
            match copy {
                crate::sync::recovery::planner::PlannedAssetCopy::BookFromLegacy {
                    book_id,
                    ..
                }
                | crate::sync::recovery::planner::PlannedAssetCopy::BookFromRemote {
                    book_id,
                    ..
                } => {
                    download_book_ids.insert(book_id.clone());
                }
                _ => {}
            }
        }
        let to_download = download_book_ids.len();

        let to_upload = if preview.scenario.is_local_only() {
            0
        } else if preview.scenario == RecoveryScenario::LegacyMigrateToV2
            && preview.will_publish_new_baseline
        {
            total_books_after
        } else {
            preview.books_to_upload_from_local.len()
        };

        let mut missing_originals: Vec<MissingOriginalItem> = Vec::new();
        let mut seen_missing = BTreeSet::new();
        let mut has_retryable_evicted_items = false;
        let mut evicted_metadata_count = 0usize;
        let mut evicted_cover_books: Vec<String> = Vec::new();

        for item in &preview.unresolved {
            match item {
                UnresolvedItem::EvictedBookOriginal { book_id } => {
                    has_retryable_evicted_items = true;
                    if seen_missing.insert(book_id.clone()) {
                        let (title, author) =
                            lookup_book_title_author(book_id, preview, local_book_meta);
                        missing_originals.push(MissingOriginalItem {
                            book_id: book_id.clone(),
                            title,
                            author,
                            status: "waiting".to_string(),
                        });
                    }
                }
                UnresolvedItem::MissingBookOriginal { book_id } => {
                    if seen_missing.insert(book_id.clone()) {
                        let (title, author) =
                            lookup_book_title_author(book_id, preview, local_book_meta);
                        missing_originals.push(MissingOriginalItem {
                            book_id: book_id.clone(),
                            title,
                            author,
                            status: "missing".to_string(),
                        });
                    }
                }
                UnresolvedItem::UnavailableBookOriginal { book_id, reason } => {
                    let lower = reason.to_ascii_lowercase();
                    let is_waiting = lower.contains("placeholder")
                        || lower.contains("evicted")
                        || lower.contains("downloading");
                    if is_waiting {
                        has_retryable_evicted_items = true;
                    }
                    if seen_missing.insert(book_id.clone()) {
                        let (title, author) =
                            lookup_book_title_author(book_id, preview, local_book_meta);
                        missing_originals.push(MissingOriginalItem {
                            book_id: book_id.clone(),
                            title,
                            author,
                            status: if is_waiting { "waiting" } else { "unavailable" }.to_string(),
                        });
                    }
                }
                UnresolvedItem::EvictedLegacyMetadata { .. }
                | UnresolvedItem::IncompleteSourceListing { .. } => {
                    has_retryable_evicted_items = true;
                    evicted_metadata_count += 1;
                }
                UnresolvedItem::EvictedCoverOriginal { book_id } => {
                    has_retryable_evicted_items = true;
                    let (title, _) =
                        lookup_book_title_author(book_id, preview, local_book_meta);
                    if !evicted_cover_books.contains(&title) {
                        evicted_cover_books.push(title);
                    }
                }
                UnresolvedItem::UnavailableCoverOriginal { book_id, reason } => {
                    let lower = reason.to_ascii_lowercase();
                    if lower.contains("placeholder")
                        || lower.contains("evicted")
                        || lower.contains("downloading")
                    {
                        has_retryable_evicted_items = true;
                        let (title, _) =
                            lookup_book_title_author(book_id, preview, local_book_meta);
                        if !evicted_cover_books.contains(&title) {
                            evicted_cover_books.push(title);
                        }
                    }
                }
                _ => {}
            }
        }

        let conflicts: Vec<PreviewConflictItem> = preview
            .conflicts
            .iter()
            .map(|c| format_conflict_item(c, preview, &entity_lookup))
            .collect();

        let mut blockers: Vec<PreviewBlockerItem> = preview
            .blockers
            .iter()
            .map(|b| format_blocker_item(b, preview, &entity_lookup, &conflicts))
            .collect();

        if evicted_metadata_count > 0
            && !blockers
                .iter()
                .any(|b| b.code == "evicted_metadata_waiting" || b.code == "unresolved_legacy_metadata")
        {
            blockers.push(PreviewBlockerItem {
                code: "evicted_metadata_waiting".to_string(),
                affected_items: Vec::new(),
                candidate_ids: Vec::new(),
                retryable: true,
            });
        }
        if !evicted_cover_books.is_empty() {
            blockers.push(PreviewBlockerItem {
                code: "evicted_covers_waiting".to_string(),
                affected_items: evicted_cover_books,
                candidate_ids: Vec::new(),
                retryable: true,
            });
        }

        let requires_upload_consent = !preview.scenario.is_local_only();

        SyncPreviewView {
            preview_handle: preview_handle.to_string(),
            scenario: preview.scenario.as_str().to_string(),
            requires_upload_consent,
            disclosure_id: requires_upload_consent
                .then(|| PROVIDER_MANAGED_DISCLOSURE_ID.to_string()),
            counts: PreviewCountsView {
                total_books_after,
                local_books,
                readable_local_books,
                remote_or_source_books,
                to_upload,
                to_download,
                in_both,
                missing_local_books,
                unavailable_originals: missing_originals.len(),
                conflicts_requiring_decision: preview.counts.conflicts_requiring_decision,
                stale_deleted_books_suppressed: preview.counts.stale_deleted_books_suppressed,
                proven_local_unpublished_edits: preview.counts.proven_local_unpublished_edits,
                local_highlights: preview.counts.local_highlights,
                local_notes: preview.counts.local_notes,
            },
            can_commit: preview.can_commit,
            already_migrated_repeat_join: preview.already_migrated_repeat_join,
            will_publish_new_baseline: preview.will_publish_new_baseline,
            missing_originals,
            conflicts,
            blockers,
            subsequent_legacy_writes_count: preview.subsequent_legacy_writes.len(),
            account_switch_notice,
            has_retryable_evicted_items,
        }
    }

    // -------------------------------------------------------------------------
    // 4. Cancel Preview / Inspection
    // -------------------------------------------------------------------------

    pub fn cancel_preview(&self, preview_handle: Option<String>) -> AppResult<()> {
        self.cancel_active_operations();
        if let Some(handle) = preview_handle {
            self.previews
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle);
            self.inspections
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle);
        } else {
            self.clear_cached_handles();
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 5. Explicit Confirmation (Local-Only Copy-Back OR Consented v2 Sync)
    // -------------------------------------------------------------------------

    pub fn confirm_sync(
        self: &Arc<Self>,
        preview_handle: &str,
        raw_decisions: HashMap<String, String>,
        acknowledged_disclosure_id: Option<String>,
        account_switch_confirmed: bool,
    ) -> AppResult<ConfirmSyncResult> {
        let backend = self.require_enabled_backend()?;
        let op_guard = self.try_begin_exclusive_op()?;

        // Consume handle atomically so stale/reused handles always fail closed!
        let stored = {
            let mut guard = self.previews.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .remove(preview_handle)
                .ok_or_else(|| sync_err("invalid_preview_handle"))?
        };

        let decisions = parse_and_validate_decisions(&raw_decisions, &stored.allowed_decisions)?;
        let cancel_flag = Arc::clone(&op_guard.cancel_flag);
        let cancel_token = op_guard.cancel_token.clone();
        let is_dev = self.resolve_is_dev_flag(&backend);
        let space = self.space_provider();

        // PATH A: Local-only copy-back — ZERO upload consent, ZERO cloud writes,
        // ZERO destination binding, ZERO worker attached!
        if stored.request.scenario.is_local_only() {
            let ro_consent = IcloudConsent::read_only_discovery();
            let resolved =
                self.resolve_and_gather(backend.as_ref(), is_dev, &ro_consent, &cancel_flag)?;

            if op_guard.is_cancelled() {
                return Err(sync_err("cancelled"));
            }

            let live_token = backend
                .current_account_token()
                .map_err(|e| sync_err(map_icloud_err_code(&e)))?
                .ok_or_else(|| sync_err("account_signed_out"))?;
            if !live_token.token_equals(stored.observed_token.as_ref()) {
                return Err(sync_err("account_mismatch"));
            }

            let inspector = ReadOnlyIcloudInspector::new(
                Arc::clone(&backend),
                resolved,
                Arc::clone(&stored.observed_token),
                Arc::clone(&cancel_flag),
                DEFAULT_MIN_FREE_SPACE_BYTES,
            )
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

            // Revalidate whole container discovery before copying!
            let discovery = inspector
                .discover_container(DEFAULT_PROBE_TIMEOUT)
                .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
            if !discovery.listing_complete {
                return Err(sync_err("incomplete_discovery"));
            }
            let current_v2_ids: BTreeSet<String> = discovery
                .v2_libraries
                .iter()
                .map(|l| l.library_id.as_str().to_string())
                .collect();
            if current_v2_ids != stored.discovered_v2_library_ids
                || discovery.has_legacy_files != stored.discovered_has_legacy_files
            {
                return Err(sync_err("stale_preview"));
            }

            if op_guard.is_cancelled() {
                return Err(sync_err("cancelled"));
            }

            let legacy_source = inspector.legacy_source(true);

            let confirmation = RecoveryConfirmation {
                request: stored.request,
                expected_preview_fingerprint: stored.preview_fingerprint,
                decisions,
                publish_approved: false,
                now_ms: None,
            };

            let report = commit_recovery_with_account_switch::<
                crate::sync::icloud::ReadOnlyIcloudProvider<SyncBackend>,
            >(
                &self.db,
                &confirmation,
                Some(&legacy_source),
                None,
                None,
                &cancel_token,
                space.as_ref(),
                None,
                None,
                None,
            )
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;

            self.invalidate_evidence_cache();
            let evidence = self.get_local_evidence_cached(true).ok();
            self.emit_library_refresh_all_books();
            self.emit_status_changed();

            return Ok(ConfirmSyncResult {
                run_id: report.run_id,
                scenario: report.scenario.as_str().to_string(),
                phase: report.phase.as_str().to_string(),
                books_copied_locally: report.books_staged_locally,
                total_local_books: evidence.map(|e| e.total_local_books).unwrap_or(0),
                awaiting_remote_confirmation: false,
                has_verified_backup: true,
            });
        }

        // PATH B: v2 Sync (EmptyDestination, JoinExistingV2, LegacyMigrateToV2)
        // Enforce mandatory pre-upload disclosure acknowledgement BEFORE ANY
        // upload consent synthesis or writable provider creation!
        let disclosure = acknowledged_disclosure_id
            .as_deref()
            .ok_or_else(|| sync_err("disclosure_not_acknowledged"))?;
        let upload_consent = IcloudConsent::for_provider_managed_sync(disclosure)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let dest = stored
            .request
            .destination
            .clone()
            .ok_or_else(|| sync_err("invalid_destination"))?;

        // Fail closed on cross-destination single-library history conflicts
        // BEFORE stopping any worker, resolving iCloud, saving secrets, or
        // mutating SQLite!
        self.verify_destination_isolation(&dest)?;

        if let Some(ref prev_dest) = stored.account_switch_from {
            if !account_switch_confirmed {
                return Err(sync_err("account_switch_confirmation_required"));
            }
            let _switch_confirm = AccountSwitchConfirmation::new(
                prev_dest.account_id.clone(),
                Arc::clone(&stored.observed_token),
                dest.library_id.clone(),
                disclosure,
            )
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

            if self.sync_worker.is_active()
                && self.sync_worker.status().state == WorkerState::PausedAccountMismatch
            {
                if self.sync_worker.shutdown(DEFAULT_SHUTDOWN_TIMEOUT) == ShutdownOutcome::TimedOut {
                    return Err(sync_err("worker_stop_timeout"));
                }
                self.clear_active_resolved_container();
            }
        }

        if self.sync_worker.is_active() {
            return Err(sync_err("worker_already_active"));
        }

        let resolved =
            self.resolve_and_gather(backend.as_ref(), is_dev, &upload_consent, &cancel_flag)?;

        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        // Re-verify live account matches the exact previewed token via native `token_equals`.
        let live_token = backend
            .current_account_token()
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?
            .ok_or_else(|| sync_err("account_signed_out"))?;
        if !live_token.token_equals(stored.observed_token.as_ref()) {
            return Err(sync_err("account_mismatch"));
        }

        // Revalidate WHOLE container discovery set BEFORE persisting consent or
        // writing a single cloud byte (blocks concurrent sibling creation!).
        let recheck_inspector = ReadOnlyIcloudInspector::new(
            Arc::clone(&backend),
            resolved.clone(),
            Arc::clone(&stored.observed_token),
            Arc::clone(&cancel_flag),
            DEFAULT_MIN_FREE_SPACE_BYTES,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        let recheck_discovery = recheck_inspector
            .discover_container(DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if !recheck_discovery.listing_complete {
            return Err(sync_err("incomplete_discovery"));
        }
        let current_v2_ids: BTreeSet<String> = recheck_discovery
            .v2_libraries
            .iter()
            .map(|l| l.library_id.as_str().to_string())
            .collect();
        if current_v2_ids.len() > 1 {
            return Err(sync_err("ambiguous_sibling_libraries"));
        }
        if current_v2_ids != stored.discovered_v2_library_ids
            || recheck_discovery.has_legacy_files != stored.discovered_has_legacy_files
        {
            return Err(sync_err("stale_preview"));
        }
        match stored.request.scenario {
            RecoveryScenario::EmptyDestination => {
                if !current_v2_ids.is_empty()
                    || recheck_discovery.has_legacy_files
                    || self.resolve_empty_discovery_library_id(&dest.account_id)?
                        != dest.library_id
                {
                    return Err(sync_err("stale_preview"));
                }
            }
            RecoveryScenario::FreshStartFromMac => {
                if !current_v2_ids.is_empty()
                    || !recheck_discovery.has_legacy_files
                    || self.resolve_fresh_start_library_id(&dest.account_id)? != dest.library_id
                {
                    return Err(sync_err("stale_preview"));
                }
                let live_legacy_fp = compute_legacy_listing_fingerprint(&recheck_inspector)?;
                if stored.fresh_start_legacy_fingerprint.as_ref() != Some(&live_legacy_fp) {
                    return Err(sync_err("stale_preview"));
                }
            }
            RecoveryScenario::JoinExistingV2 => {
                if current_v2_ids.len() != 1 || !current_v2_ids.contains(dest.library_id.as_str()) {
                    return Err(sync_err("stale_preview"));
                }
            }
            RecoveryScenario::LegacyMigrateToV2 => {
                if stored.blocked_unverified_existing_v2 {
                    return Err(sync_err("incomplete_remote_migration"));
                }
                if current_v2_ids.is_empty() {
                    if self.resolve_empty_discovery_library_id(&dest.account_id)?
                        != dest.library_id
                    {
                        return Err(sync_err("stale_preview"));
                    }
                } else {
                    if current_v2_ids.len() != 1
                        || !current_v2_ids.contains(dest.library_id.as_str())
                    {
                        return Err(sync_err("stale_preview"));
                    }
                    // An existing v2 folder on LegacyMigrateToV2 MUST already
                    // have a verified writer or migration baseline unless this
                    // exact account/destination is a proven interrupted initial
                    // setup.
                    if !self
                        .is_proven_interrupted_initial_setup(&dest.account_id, &dest.library_id)?
                    {
                        let ro_recheck =
                            recheck_inspector.read_only_provider(dest.library_id.clone(), false);
                        let (rem_state, scans) =
                            crate::sync::publish::reconstruct_library_view_with_mode(
                                &ro_recheck,
                                &dest.library_id,
                                Some(ProtectionMode::ProviderManaged),
                            )
                            .map_err(|_| sync_err("incomplete_remote_migration"))?;
                        let rem_writers: BTreeSet<_> = scans
                            .iter()
                            .filter_map(|(wid, s)| s.selected.is_some().then_some(*wid))
                            .collect();
                        let bl_disc = crate::sync::recovery::discover_and_verify_remote_baselines(
                            &ro_recheck,
                            &dest.library_id,
                            PublicationRuntimeMode::Production,
                            &rem_state,
                            &rem_writers,
                        )
                        .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
                        if rem_writers.is_empty()
                            && matches!(
                                bl_disc,
                                crate::sync::recovery::RemoteBaselineDiscovery::None
                            )
                        {
                            return Err(sync_err("incomplete_remote_migration"));
                        }
                    }
                }
            }
            RecoveryScenario::LegacyLocalCopyBack => {}
        }

        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        let legacy_source = if stored.uses_legacy_source {
            Some(recheck_inspector.legacy_source(true))
        } else if stored.audit_legacy_source {
            // Audit-only recheck on normal v2 join: strictly read-only without
            // triggering materialization of unused legacy book originals!
            Some(recheck_inspector.legacy_source(false))
        } else {
            None
        };

        let is_fresh_start = stored.request.scenario == RecoveryScenario::FreshStartFromMac;
        let resolved_for_verify = resolved.clone();
        let mut provider = IcloudProvider::new(
            Arc::clone(&backend),
            resolved,
            dest.library_id.clone(),
            Arc::clone(&stored.observed_token),
            self.staging_dir(),
            IcloudProviderConfig::default(),
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let live_observer = LiveIcloudAccountObserver {
            backend: Arc::clone(&backend),
            expected_token: Arc::clone(&stored.observed_token),
            expected_opaque_account_id: dest.account_id.clone(),
        };

        let token_was_preexisting = self
            .secrets
            .get(&format!("{SECRET_ACCOUNT_TOKEN_PREFIX}{}", dest.account_id))
            .is_some();
        let now_ms = chrono::Utc::now().timestamp_millis();

        save_bound_account_token(
            &self.secrets,
            &dest.account_id,
            stored.observed_token.as_ref(),
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        save_persisted_sync_consent(
            &self.secrets,
            &self.device.device_uuid,
            &dest,
            disclosure,
            now_ms,
        )
        .map_err(|e| {
            if !token_was_preexisting {
                delete_account_token_secret(&self.secrets, &dest.account_id);
            }
            sync_err(map_icloud_err_code(&e))
        })?;

        if op_guard.is_cancelled() {
            let _ = delete_persisted_sync_consent(&self.secrets, &dest);
            if !token_was_preexisting {
                delete_account_token_secret(&self.secrets, &dest.account_id);
            }
            return Err(sync_err("cancelled"));
        }

        let confirmation = RecoveryConfirmation {
            request: stored.request,
            expected_preview_fingerprint: stored.preview_fingerprint,
            decisions,
            publish_approved: true,
            now_ms: Some(now_ms),
        };

        let commit_res = commit_recovery_with_account_switch(
            &self.db,
            &confirmation,
            legacy_source
                .as_ref()
                .map(|s| s as &dyn crate::sync::recovery::LegacySource),
            Some(&mut provider),
            Some(&live_observer),
            &cancel_token,
            space.as_ref(),
            None,
            None,
            stored.account_switch_from.as_ref(),
        );

        let report = match commit_res {
            Ok(r) => r,
            Err(err) => {
                let err_code = map_recovery_err_code(&err);
                let still_bound = load_active_destination(&self.db)
                    .ok()
                    .flatten()
                    .is_some_and(|a| a.destination == dest);
                if !still_bound {
                    let _ = delete_persisted_sync_consent(&self.secrets, &dest);
                    // Only remove a newly saved opaque account token when we
                    // positively confirm NO matching destination (including
                    // inactive paused/disconnected rows) or recovery run
                    // remains in SQLite; otherwise keep the opaque identity
                    // mapping so same-account retry after post-commit sign-out
                    // can recognize its own account & library cleanly!
                    let has_persisted_account_row = self
                        .account_has_any_persisted_destination_or_run(&dest.account_id)
                        .unwrap_or(true);
                    if !token_was_preexisting && !has_persisted_account_row {
                        delete_account_token_secret(&self.secrets, &dest.account_id);
                    }
                } else {
                    if is_fresh_start {
                        if let Ok(Some(pending)) = self.find_pending_publication_run(&dest) {
                            let _ = self.record_fresh_start_origin(
                                &dest,
                                &pending.run_id,
                                Some(err_code.to_string()),
                            );
                        }
                    }
                    *self
                        .startup_error_code
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(err_code.to_string());
                    *self
                        .pending_pub_pause_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(err_code.to_string());
                }
                self.invalidate_evidence_cache();
                // Always refresh library + status on error because a failed
                // first PUT or post-commit cancellation may have committed
                // local rows and preserved a guarded rollback backup!
                self.emit_library_refresh_all_books();
                self.emit_status_changed();
                return Err(sync_err(err_code));
            }
        };

        if is_fresh_start {
            self.record_fresh_start_origin(&dest, &report.run_id, None)?;
        }

        // Keep ONE publication owner through pending recovery:
        // Attach `SyncWorker` ONLY when M5a's run reached `Completed` AND this
        // operation was NOT cancelled/disconnected concurrently! When `phase ==
        // Publishing`, M5a `resume_recovery` owns finalization; capture any
        // sibling/pause reason from `reconcile_report` and schedule a single,
        // cancellable background follow-up if confirmation is still pending.
        let mut schedule_followup_dest: Option<DestinationKey> = None;
        if report.phase == RecoveryRunPhase::Completed
            && !report.awaiting_remote_confirmation
            && !op_guard.is_cancelled()
            && !self.shutting_down.load(Ordering::Acquire)
        {
            self.clear_pending_pub_pause_state();
            if is_fresh_start {
                let _ = self.promote_legacy_reset_if_upload_verified(
                    &backend,
                    &resolved_for_verify,
                    &stored.observed_token,
                    &dest,
                    &op_guard.cancel_flag,
                );
            }
            if let Some(binding_token) = report.binding_token.clone() {
                if !self.sync_worker.is_active() {
                    if let Err(err) = self.sync_worker.attach(
                        binding_token,
                        PublicationRuntimeMode::Production,
                        &upload_consent,
                        provider,
                        self.worker_config(),
                    ) {
                        *self
                            .startup_error_code
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) =
                            Some(map_icloud_err_code(&err).to_string());
                    } else {
                        self.set_active_resolved_container(dest.clone(), resolved_for_verify);
                        *self
                            .startup_error_code
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = None;
                    }
                }
            }
        } else if report.phase == RecoveryRunPhase::Publishing
            && !op_guard.is_cancelled()
            && !self.shutting_down.load(Ordering::Acquire)
        {
            let paused_needs_user = report
                .reconcile_report
                .as_ref()
                .is_some_and(|rec| self.record_reconcile_pause_state(rec));
            if !paused_needs_user {
                schedule_followup_dest = Some(dest.clone());
            }
        }

        // Keep refresh + status callbacks strictly UNDER `op_guard` (gated on
        // cancellation) so disconnect/reset teardown never finishes ahead of
        // late callbacks from this confirm!
        self.invalidate_evidence_cache();
        let evidence = self.get_local_evidence_cached(true).ok();
        let was_cancelled = op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire);
        if !was_cancelled {
            self.emit_library_refresh_all_books();
            self.emit_status_changed();
        }

        drop(op_guard);
        if !was_cancelled {
            if let Some(followup_dest) = schedule_followup_dest {
                self.schedule_pending_publication_followup(followup_dest);
            }
        }

        Ok(ConfirmSyncResult {
            run_id: report.run_id,
            scenario: report.scenario.as_str().to_string(),
            phase: report.phase.as_str().to_string(),
            books_copied_locally: report.books_staged_locally,
            total_local_books: evidence.map(|e| e.total_local_books).unwrap_or(0),
            awaiting_remote_confirmation: report.awaiting_remote_confirmation,
            has_verified_backup: true,
        })
    }

    // -------------------------------------------------------------------------
    // 6. Manual Sync, Retry, Per-Book Retry, Same-Account Resume
    // -------------------------------------------------------------------------

    pub fn sync_now(self: &Arc<Self>) -> AppResult<LibrarySyncStatusSnapshot> {
        let _backend = self.require_enabled_backend()?;
        if self.has_rolling_back_run()? {
            return Err(sync_err("recovery_rollback_in_progress"));
        }
        let _ = load_recovery_runs(&self.db).map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        if self.sync_worker.is_active() {
            let st = self.sync_worker.status();
            if st.state == WorkerState::PausedAccountMismatch {
                return self.resume_same_account();
            }
            let _op_guard = self.try_begin_exclusive_op()?;
            if self.has_rolling_back_run()? {
                return Err(sync_err("recovery_rollback_in_progress"));
            }
            let _ =
                load_recovery_runs(&self.db).map_err(|e| sync_err(map_recovery_err_code(&e)))?;
            if let Ok(Some(active)) = load_active_destination(&self.db) {
                self.verify_destination_isolation(&active.destination)?;
            }
            if self.sync_worker.is_active() {
                self.sync_worker.trigger_manual_sync();
                let _ = self.sync_worker.flush_now(Duration::from_secs(5), false);
            }
            if let Ok(Some(active)) = load_active_destination(&self.db) {
                let _ = self.try_promote_verifying_legacy_reset(
                    &_backend,
                    &active.destination,
                    &_op_guard.cancel_flag,
                );
            }
            self.invalidate_evidence_cache();
            return self.get_status();
        }
        self.try_attach_or_resume_active_destination(false)?;
        self.invalidate_evidence_cache();
        self.get_status()
    }

    pub fn retry_sync(self: &Arc<Self>) -> AppResult<LibrarySyncStatusSnapshot> {
        let _backend = self.require_enabled_backend()?;
        if self.has_rolling_back_run()? {
            return Err(sync_err("recovery_rollback_in_progress"));
        }
        let _ = load_recovery_runs(&self.db).map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        if self.sync_worker.is_active() {
            let st = self.sync_worker.status();
            if st.state == WorkerState::PausedAccountMismatch {
                return self.resume_same_account();
            }
            let _op_guard = self.try_begin_exclusive_op()?;
            if self.has_rolling_back_run()? {
                return Err(sync_err("recovery_rollback_in_progress"));
            }
            let _ =
                load_recovery_runs(&self.db).map_err(|e| sync_err(map_recovery_err_code(&e)))?;
            if let Ok(Some(active)) = load_active_destination(&self.db) {
                self.verify_destination_isolation(&active.destination)?;
                let tok = BindingToken {
                    destination: active.destination,
                    binding_epoch: active.binding_epoch,
                };
                let _ =
                    retry_all_downloads(&self.db, &tok, PublicationRuntimeMode::Production, true);
            }
            if self.sync_worker.is_active() {
                self.sync_worker.trigger_manual_retry();
                let _ = self.sync_worker.flush_now(Duration::from_secs(5), true);
            }
            if let Ok(Some(active)) = load_active_destination(&self.db) {
                let _ = self.try_promote_verifying_legacy_reset(
                    &_backend,
                    &active.destination,
                    &_op_guard.cancel_flag,
                );
            }
            self.invalidate_evidence_cache();
            return self.get_status();
        }
        self.try_attach_or_resume_active_destination(true)?;
        self.invalidate_evidence_cache();
        self.get_status()
    }

    pub fn retry_book_download(
        self: &Arc<Self>,
        book_id: &str,
    ) -> AppResult<LibrarySyncStatusSnapshot> {
        let _backend = self.require_enabled_backend()?;
        if self.has_rolling_back_run()? {
            return Err(sync_err("recovery_rollback_in_progress"));
        }
        let _ = load_recovery_runs(&self.db).map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        if self.sync_worker.is_active() {
            let _op_guard = self.try_begin_exclusive_op()?;
            let active = load_active_destination(&self.db)
                .map_err(|_| sync_err("destination_not_bound"))?
                .ok_or_else(|| sync_err("destination_not_bound"))?;
            self.verify_destination_isolation(&active.destination)?;
            let tok = BindingToken {
                destination: active.destination,
                binding_epoch: active.binding_epoch,
            };
            let _ = retry_download(
                &self.db,
                &tok,
                PublicationRuntimeMode::Production,
                book_id,
                AssetKind::BookFile,
            );
            let _ = retry_download(
                &self.db,
                &tok,
                PublicationRuntimeMode::Production,
                book_id,
                AssetKind::Cover,
            );
            if self.sync_worker.is_active() {
                self.sync_worker.trigger_manual_retry();
                let _ = self.sync_worker.flush_now(Duration::from_secs(5), true);
            }
            self.emit_single_book_refresh(book_id);
            self.invalidate_evidence_cache();
            return self.get_status();
        }
        {
            let _op_guard = self.try_begin_exclusive_op()?;
            let active = load_active_destination(&self.db)
                .map_err(|_| sync_err("destination_not_bound"))?
                .ok_or_else(|| sync_err("destination_not_bound"))?;
            self.verify_destination_isolation(&active.destination)?;
            let tok = BindingToken {
                destination: active.destination,
                binding_epoch: active.binding_epoch,
            };
            let _ = retry_download(
                &self.db,
                &tok,
                PublicationRuntimeMode::Production,
                book_id,
                AssetKind::BookFile,
            );
            let _ = retry_download(
                &self.db,
                &tok,
                PublicationRuntimeMode::Production,
                book_id,
                AssetKind::Cover,
            );
        }
        self.try_attach_or_resume_active_destination(true)?;
        self.emit_single_book_refresh(book_id);
        self.invalidate_evidence_cache();
        self.get_status()
    }

    pub fn resume_same_account(self: &Arc<Self>) -> AppResult<LibrarySyncStatusSnapshot> {
        let backend = self.require_enabled_backend()?;
        let op_guard = self.try_begin_exclusive_op()?;

        if self.has_rolling_back_run()? {
            return Err(sync_err("recovery_rollback_in_progress"));
        }

        // Validate paused row, unfinished setup gate, and persisted consent
        // BEFORE resolving or stopping any worker!
        let paused = self
            .load_latest_paused_icloud_destination()?
            .ok_or_else(|| sync_err("destination_not_bound"))?;
        if paused.status != DestinationStatus::PausedAccountMismatch {
            return Err(sync_err("destination_not_paused"));
        }
        self.verify_destination_isolation(&paused.destination)?;
        if self.destination_has_unfinished_cancelled_setup(&paused.destination)? {
            // Cancelled unfinished setup (e.g., failed first baseline PUT +
            // sign-out) MUST NOT reactivate the ordinary worker without
            // confirmed disconnect + fresh preview & explicit re-approval!
            return Err(sync_err("reapproval_required"));
        }
        let consent = verify_persisted_sync_consent(
            &self.secrets,
            &self.device.device_uuid,
            &paused.destination,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        // Resolve & gather FIRST (using verified consent) so a cold native
        // macOS backend authorizes container access BEFORE reading
        // `current_account_token()`!
        let is_dev = self.resolve_is_dev_flag(&backend);
        let resolved =
            self.resolve_and_gather(backend.as_ref(), is_dev, &consent, &op_guard.cancel_flag)?;
        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        let bound_token_check = load_bound_account_token(
            &self.secrets,
            backend.as_ref(),
            &paused.destination.account_id,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        let live_token = backend
            .current_account_token()
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?
            .ok_or_else(|| sync_err("account_signed_out"))?;
        if !live_token.token_equals(bound_token_check.as_ref()) {
            return Err(sync_err("account_mismatch"));
        }

        // Revalidate remote container discovery BEFORE reactivating the paused
        // binding so ambiguous siblings or a vanished previously established
        // destination fail closed with zero writes and zero worker attach.
        let resume_inspector = ReadOnlyIcloudInspector::new(
            Arc::clone(&backend),
            resolved.clone(),
            Arc::clone(&live_token),
            Arc::clone(&op_guard.cancel_flag),
            DEFAULT_MIN_FREE_SPACE_BYTES,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        let resume_discovery = resume_inspector
            .discover_container(DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if !resume_discovery.listing_complete {
            return Err(sync_err("incomplete_discovery"));
        }
        if resume_discovery.v2_libraries.len() > 1 {
            return Err(sync_err("ambiguous_sibling_libraries"));
        }
        if resume_discovery.v2_libraries.len() == 1
            && resume_discovery.v2_libraries[0].library_id != paused.destination.library_id
        {
            return Err(sync_err("remote_library_missing"));
        }
        if resume_discovery.v2_libraries.is_empty()
            && self.destination_was_previously_established(&paused.destination)?
        {
            return Err(sync_err("remote_library_missing"));
        }
        drop(resume_inspector);

        if self.sync_worker.is_active()
            && self.sync_worker.shutdown(DEFAULT_SHUTDOWN_TIMEOUT) == ShutdownOutcome::TimedOut
        {
            return Err(sync_err("worker_stop_timeout"));
        }

        let binding_token = resume_icloud_if_same_account(
            &self.db,
            &self.secrets,
            backend.as_ref(),
            &paused.destination,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        // Invalidate any pre-pause legacy reset review handles because
        // `binding_epoch` just incremented on same-account resume.
        self.legacy_reset_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        // If the resumed destination still has a pending M5a `Publishing` run,
        // finalize it via M5a FIRST before attaching `SyncWorker`!
        let active_after = load_active_destination(&self.db)
            .map_err(|_| sync_err("destination_not_bound"))?
            .ok_or_else(|| sync_err("destination_not_bound"))?;
        let dest_for_followup = active_after.destination.clone();
        match self.finalize_pending_publication_if_needed(
            &backend,
            &active_after,
            &consent,
            &op_guard,
        )? {
            FinalizationOutcome::Completed => {}
            FinalizationOutcome::StillPending => {
                *self
                    .startup_error_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                let cancelled =
                    op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire);
                if !cancelled {
                    self.emit_status_changed();
                }
                drop(op_guard);
                if !cancelled {
                    self.schedule_pending_publication_followup(dest_for_followup);
                }
                return self.get_status();
            }
            FinalizationOutcome::PausedNeedsUser => {
                if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
                    self.emit_status_changed();
                }
                return self.get_status();
            }
        }

        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        let resolved_for_worker =
            self.resolve_and_gather(backend.as_ref(), is_dev, &consent, &op_guard.cancel_flag)?;
        let bound_token = load_bound_account_token(
            &self.secrets,
            backend.as_ref(),
            &binding_token.destination.account_id,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let resolved_for_cache = resolved_for_worker.clone();
        let bound_for_verify = Arc::clone(&bound_token);
        let dest_for_cache = binding_token.destination.clone();
        let provider = IcloudProvider::new(
            Arc::clone(&backend),
            resolved_for_worker,
            binding_token.destination.library_id.clone(),
            bound_token,
            self.staging_dir(),
            IcloudProviderConfig::default(),
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        // Drop `resolved` from earlier check (explicitly superseded by `resolved_for_worker`).
        drop(resolved);

        if op_guard.is_cancelled() {
            return Err(sync_err("cancelled"));
        }

        let mut cfg = self.worker_config();
        cfg.run_launch_pass = false;
        self.sync_worker
            .attach(
                binding_token,
                PublicationRuntimeMode::Production,
                &consent,
                provider,
                cfg,
            )
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        self.set_active_resolved_container(dest_for_cache.clone(), resolved_for_cache.clone());
        let _ = self.promote_legacy_reset_if_upload_verified(
            &backend,
            &resolved_for_cache,
            &bound_for_verify,
            &dest_for_cache,
            &op_guard.cancel_flag,
        );

        self.clear_pending_pub_pause_state();
        *self
            .startup_error_code
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.sync_worker.flush_now(Duration::from_secs(5), true);
        self.invalidate_evidence_cache();
        if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
            self.emit_status_changed();
        }
        self.get_status()
    }

    fn try_attach_or_resume_active_destination(
        self: &Arc<Self>,
        force_retry: bool,
    ) -> AppResult<()> {
        // Acquire exclusive op guard BEFORE trusting cached paused/active
        // destination or persisted consent so teardown can never race!
        let op_guard = self.try_begin_exclusive_op()?;
        if self.has_rolling_back_run()? {
            return Err(sync_err("recovery_rollback_in_progress"));
        }
        if let Some(paused) = self.load_latest_paused_icloud_destination()? {
            if paused.status == DestinationStatus::PausedAccountMismatch {
                drop(op_guard);
                let _ = self.resume_same_account()?;
                return Ok(());
            }
        }
        let Some(active) = load_active_destination(&self.db)
            .map_err(|_| sync_err("destination_not_bound"))?
            .filter(|d| d.destination.provider == ICLOUD_PROVIDER_NAME)
        else {
            return Err(sync_err("destination_not_bound"));
        };
        // Verify destination isolation & recovery run inventory BEFORE attaching!
        self.verify_destination_isolation(&active.destination)?;
        let _ = self.find_pending_publication_run(&active.destination)?;
        if force_retry {
            let tok = BindingToken {
                destination: active.destination.clone(),
                binding_epoch: active.binding_epoch,
            };
            let _ = retry_all_downloads(&self.db, &tok, PublicationRuntimeMode::Production, true);
        }
        let consent = verify_persisted_sync_consent(
            &self.secrets,
            &self.device.device_uuid,
            &active.destination,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let dest_for_followup = active.destination.clone();
        let outcome =
            self.resume_confirmed_destination_blocking(active, consent, false, &op_guard, true);
        drop(op_guard);
        if outcome == FinalizationOutcome::StillPending {
            self.schedule_pending_publication_followup(dest_for_followup);
        }
        if self.sync_worker.is_active() {
            let _ = self
                .sync_worker
                .flush_now(Duration::from_secs(5), force_retry);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 7. Safe Disconnect (keeps local books/edits/history, leaves iCloud intact)
    // -------------------------------------------------------------------------

    pub fn disconnect(&self) -> AppResult<LibrarySyncStatusSnapshot> {
        let _backend = self.require_enabled_backend()?;

        // Reserve teardown slot, cancel pending follow-up and in-flight work,
        // wait boundedly until active ops unwind, and keep teardown reserved
        // until disconnect finishes!
        let (_teardown_guard, _) =
            self.begin_teardown_and_wait_for_active_ops(DEFAULT_SHUTDOWN_TIMEOUT)?;

        let active_before = load_active_destination(&self.db)
            .map_err(|_| sync_err("disconnect_failed"))?
            .filter(|d| d.destination.provider == ICLOUD_PROVIDER_NAME);
        let paused_before = self
            .load_latest_paused_icloud_destination()
            .map_err(|_| sync_err("disconnect_failed"))?;

        // Stop & disconnect active worker FIRST (propagating errors, timeouts,
        // AND checking lingering threads from any earlier timed-out stop!).
        let stop_outcome = self
            .sync_worker
            .disconnect(DEFAULT_SHUTDOWN_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if stop_outcome == ShutdownOutcome::TimedOut || self.sync_worker.has_lingering_runtime() {
            return Err(sync_err("worker_stop_timeout"));
        }
        self.clear_active_resolved_container();

        // Persist SQLite disconnection if the worker hadn't already persisted it,
        // close any in-progress Publishing run for that destination (so restart
        // doesn't demand revoked consent while local data & separate history
        // remain intact), and revoke consent.
        if let Some(ref dest) = active_before {
            let still_active = load_active_destination(&self.db)
                .map_err(|_| sync_err("disconnect_failed"))?
                .is_some_and(|a| a.destination == dest.destination);
            if still_active {
                let tok = BindingToken {
                    destination: dest.destination.clone(),
                    binding_epoch: dest.binding_epoch,
                };
                disconnect_destination(&self.db, &tok)
                    .map_err(|_| sync_err("disconnect_failed"))?;
            }
            mark_pending_publication_cancelled_on_disconnect(&self.db, &dest.destination)
                .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
            delete_persisted_sync_consent(&self.secrets, &dest.destination)?;
            if self.recover_or_load_legacy_reset_origin(&dest.destination).is_some() {
                revoke_persisted_legacy_reset_origin(
                    &self.secrets,
                    &self.device.device_uuid,
                    &dest.destination,
                )?;
            }
        }
        if let Some(ref paused) = paused_before {
            let now = chrono::Utc::now().timestamp_millis();
            {
                let mut conn = self
                    .db
                    .conn
                    .lock()
                    .map_err(|_| sync_err("disconnect_failed"))?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| sync_err("disconnect_failed"))?;
                tx.execute(
                    "UPDATE sync_destinations
                     SET status = 'disconnected', is_active = 0, pause_reason = NULL, updated_at = ?1
                     WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4",
                    params![
                        now,
                        paused.destination.provider,
                        paused.destination.account_id,
                        paused.destination.library_id.as_str(),
                    ],
                )
                .map_err(|_| sync_err("disconnect_failed"))?;
                tx.execute(
                    "UPDATE sync_local_state
                     SET capture_state = 'disconnected', updated_at = ?1
                     WHERE id = 1 AND capture_state = 'active'",
                    params![now],
                )
                .map_err(|_| sync_err("disconnect_failed"))?;
                tx.commit().map_err(|_| sync_err("disconnect_failed"))?;
            }
            mark_pending_publication_cancelled_on_disconnect(&self.db, &paused.destination)
                .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
            delete_persisted_sync_consent(&self.secrets, &paused.destination)?;
            if self
                .recover_or_load_legacy_reset_origin(&paused.destination)
                .is_some()
            {
                revoke_persisted_legacy_reset_origin(
                    &self.secrets,
                    &self.device.device_uuid,
                    &paused.destination,
                )?;
            }
        }

        self.clear_pending_pub_pause_state();
        *self
            .startup_error_code
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.boot_resume_started.store(false, Ordering::Release);
        self.clear_cached_handles();
        self.invalidate_evidence_cache();
        self.emit_status_changed();
        self.get_status()
    }

    // -------------------------------------------------------------------------
    // 8. Interrupted Recovery Resume, Guarded Rollback, Cancel
    // -------------------------------------------------------------------------

    /// Shared guarded local rollback execution used by BOTH `rollback_recovery`
    /// and `resume_recovery_run` (when an interrupted `RollingBack` disk
    /// journal is active). Runs ZERO provider access; on stale rejection after
    /// an interrupted `BeforeDbRestore` rollback, `rollback_recovery_run` resets
    /// the disk journal back to its pre-rollback phase and we invalidate cached
    /// evidence + emit a status refresh so sync is never wedged in `rolling_back`.
    fn execute_guarded_local_rollback(
        &self,
        run_id: &str,
        target_dest: Option<DestinationKey>,
        previous_phase: Option<RecoveryRunPhase>,
        op_guard: &ExclusiveOpGuard,
    ) -> AppResult<RecoveryActionResult> {
        self.cancel_pending_pub_followup();
        self.clear_cached_handles();
        if self.sync_worker.is_active()
            && self.sync_worker.shutdown(DEFAULT_SHUTDOWN_TIMEOUT) == ShutdownOutcome::TimedOut
        {
            return Err(sync_err("worker_stop_timeout"));
        }
        if self.sync_worker.has_lingering_runtime() {
            return Err(sync_err("worker_stop_timeout"));
        }
        self.clear_active_resolved_container();

        let rb_report = match rollback_recovery_run(&self.db, run_id) {
            Ok(rep) => rep,
            Err(err) => {
                // Always invalidate evidence & notify UI when rollback rejects
                // (e.g. stale interrupted `BeforeDbRestore` journal reset back
                // to its pre-rollback SQLite phase by `rollback_recovery_run`).
                self.invalidate_evidence_cache();
                if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
                    self.emit_status_changed();
                }
                return Err(sync_err(map_recovery_err_code(&err)));
            }
        };

        if let Some(ref dest) = target_dest {
            delete_persisted_sync_consent(&self.secrets, dest)?;
            let was_fresh_journal = self
                .read_validated_disk_journal(run_id)
                .is_ok_and(|j| j.scenario == RecoveryScenario::FreshStartFromMac);
            if was_fresh_journal
                || load_verified_legacy_reset_origin(&self.secrets, &self.device.device_uuid, dest)
                    .is_some()
            {
                revoke_persisted_legacy_reset_origin(&self.secrets, &self.device.device_uuid, dest)?;
            }
        }
        self.clear_pending_pub_pause_state();
        self.boot_resume_started.store(false, Ordering::Release);
        self.invalidate_evidence_cache();
        let evidence = self.get_local_evidence_cached(true).ok();
        if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
            self.emit_library_refresh_all_books();
            self.emit_status_changed();
        }
        Ok(RecoveryActionResult {
            run_id: rb_report.run_id,
            previous_phase: previous_phase.map(|p| p.as_str().to_string()),
            final_phase: RecoveryRunPhase::RolledBack.as_str().to_string(),
            restored_from_rollback: true,
            restored_file_count: rb_report.restored_file_count,
            removed_new_file_count: rb_report.removed_new_file_count,
            total_local_books: evidence.map(|e| e.total_local_books).unwrap_or(0),
        })
    }

    pub fn resume_recovery_run(
        self: &Arc<Self>,
        run_id: &str,
    ) -> AppResult<RecoveryActionResult> {
        let backend = self.require_enabled_backend()?;
        let op_guard = self.try_begin_exclusive_op()?;

        // Validate canonical run ID, contained non-symlink run directory,
        // matching journal ID, and authoritative effective phase (where a disk
        // `RollingBack` journal ALWAYS takes precedence over DB) FIRST!
        let (maybe_rec, effective_phase) =
            self.validate_recovery_run_for_action(run_id, RecoveryActionKind::Resume)?;

        // Route interrupted `RollingBack` directly through the shared guarded
        // local rollback path (skipping read-only precheck so stale
        // `BeforeDbRestore` journals reset cleanly out of `RollingBack`!).
        if effective_phase == RecoveryRunPhase::RollingBack {
            let target_dest = maybe_rec.as_ref().and_then(|r| {
                let p = r.provider.as_ref()?;
                let a = r.account_id.as_ref()?;
                let l = LibraryId::parse(r.library_id.as_deref()?).ok()?;
                DestinationKey::new(p, a, l).ok()
            });
            return self.execute_guarded_local_rollback(
                run_id,
                target_dest,
                Some(RecoveryRunPhase::RollingBack),
                &op_guard,
            );
        }

        let needs_provider = maybe_rec.as_ref().is_some_and(|r| {
            !r.scenario.is_local_only()
                && matches!(
                    effective_phase,
                    RecoveryRunPhase::DbCommitted | RecoveryRunPhase::Publishing
                )
        });

        let mut schedule_followup_dest: Option<DestinationKey> = None;

        let report = if needs_provider {
            let rec = maybe_rec.as_ref().expect("checked");
            let account_id = rec
                .account_id
                .clone()
                .ok_or_else(|| sync_err("destination_not_bound"))?;
            let lib_raw = rec
                .library_id
                .clone()
                .ok_or_else(|| sync_err("invalid_library_id"))?;
            let library_id =
                LibraryId::parse(&lib_raw).map_err(|_| sync_err("invalid_library_id"))?;
            let dest = DestinationKey::new(ICLOUD_PROVIDER_NAME, account_id.clone(), library_id)
                .map_err(|_| sync_err("invalid_destination"))?;

            let consent = verify_persisted_sync_consent(
                &self.secrets,
                &self.device.device_uuid,
                &dest,
            )
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

            // Resolve & gather FIRST (using verified consent) so a cold native
            // macOS backend authorizes container access BEFORE reading
            // `current_account_token()`!
            let is_dev = self.resolve_is_dev_flag(&backend);
            let resolved = self.resolve_and_gather(
                backend.as_ref(),
                is_dev,
                &consent,
                &op_guard.cancel_flag,
            )?;

            if op_guard.is_cancelled() {
                return Err(sync_err("cancelled"));
            }

            let bound_token =
                load_bound_account_token(&self.secrets, backend.as_ref(), &account_id)
                    .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
            let live_token = backend
                .current_account_token()
                .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
            let observed_id = match live_token {
                Some(ref live) if live.token_equals(bound_token.as_ref()) => {
                    Some(account_id.as_str())
                }
                Some(_) => Some("icloud-unmatched-account"),
                None => None,
            };

            if op_guard.is_cancelled() {
                return Err(sync_err("cancelled"));
            }

            // Route account sign-out / swap directly to M5a's durable no-provider
            // pause path BEFORE constructing `IcloudProvider`! Handle the actual
            // Result (Ok or Err) cleanly without panicking on Ok(Cancelled) and
            // propagating any durable pause persistence failure!
            if observed_id != Some(account_id.as_str()) {
                drop(resolved);
                match resume_recovery_cancellable::<
                    crate::sync::icloud::ReadOnlyIcloudProvider<SyncBackend>,
                >(
                    &self.db,
                    run_id,
                    None,
                    PublicationRuntimeMode::Production,
                    observed_id,
                    Some(&op_guard.cancel_token),
                    None,
                ) {
                    Ok(rep) => {
                        self.clear_pending_pub_pause_state();
                        self.invalidate_evidence_cache();
                        let evidence = self.get_local_evidence_cached(true).ok();
                        if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
                            self.emit_library_refresh_all_books();
                            self.emit_status_changed();
                        }
                        return Ok(RecoveryActionResult {
                            run_id: rep.run_id,
                            previous_phase: Some(rep.previous_phase.as_str().to_string()),
                            final_phase: rep.final_phase.as_str().to_string(),
                            restored_from_rollback: rep.restored_from_rollback,
                            restored_file_count: 0,
                            removed_new_file_count: 0,
                            total_local_books: evidence.map(|e| e.total_local_books).unwrap_or(0),
                        });
                    }
                    Err(err) => {
                        self.clear_pending_pub_pause_state();
                        self.invalidate_evidence_cache();
                        if !op_guard.is_cancelled() && !self.shutting_down.load(Ordering::Acquire) {
                            self.emit_status_changed();
                        }
                        return Err(sync_err(map_recovery_err_code(&err)));
                    }
                }
            }

            let resolved_for_verify = resolved.clone();
            let mut provider = IcloudProvider::new(
                Arc::clone(&backend),
                resolved,
                dest.library_id.clone(),
                Arc::clone(&bound_token),
                self.staging_dir(),
                IcloudProviderConfig::default(),
            )
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

            let rep = resume_recovery_cancellable(
                &self.db,
                run_id,
                Some(&mut provider),
                PublicationRuntimeMode::Production,
                observed_id,
                Some(&op_guard.cancel_token),
                None,
            )
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;

            // Attach the single worker ONLY once M5a finalizes the run to `Completed`
            // AND this operation was NOT cancelled concurrently!
            if rep.final_phase == RecoveryRunPhase::Completed
                && !op_guard.is_cancelled()
                && !self.shutting_down.load(Ordering::Acquire)
            {
                self.clear_pending_pub_pause_state();
                let _ = self.promote_legacy_reset_if_upload_verified(
                    &backend,
                    &resolved_for_verify,
                    &bound_token,
                    &dest,
                    &op_guard.cancel_flag,
                );
                if let Ok(Some(active)) = load_active_destination(&self.db) {
                    if active.destination == dest && !self.sync_worker.is_active() {
                        let tok = BindingToken {
                            destination: active.destination,
                            binding_epoch: active.binding_epoch,
                        };
                        if self
                            .sync_worker
                            .attach(
                                tok,
                                PublicationRuntimeMode::Production,
                                &consent,
                                provider,
                                self.worker_config(),
                            )
                            .is_ok()
                        {
                            self.set_active_resolved_container(dest.clone(), resolved_for_verify);
                        }
                    }
                }
            } else if rep.final_phase == RecoveryRunPhase::Publishing
                && !op_guard.is_cancelled()
                && !self.shutting_down.load(Ordering::Acquire)
            {
                let paused_needs_user = rep
                    .reconcile_report
                    .as_ref()
                    .is_some_and(|rec| self.record_reconcile_pause_state(rec));
                if !paused_needs_user {
                    schedule_followup_dest = Some(dest);
                }
            }
            rep
        } else {
            resume_recovery::<crate::sync::icloud::ReadOnlyIcloudProvider<SyncBackend>>(
                &self.db,
                run_id,
                None,
                PublicationRuntimeMode::OfflineSimulator,
                None,
                None,
            )
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?
        };

        // Keep refresh + status callbacks strictly UNDER `op_guard` (gated on
        // cancellation) so disconnect/reset teardown never finishes ahead of
        // late callbacks!
        self.invalidate_evidence_cache();
        let evidence = self.get_local_evidence_cached(true).ok();
        let was_cancelled = op_guard.is_cancelled() || self.shutting_down.load(Ordering::Acquire);
        if !was_cancelled {
            self.emit_library_refresh_all_books();
            self.emit_status_changed();
        }

        drop(op_guard);
        if !was_cancelled {
            if let Some(followup_dest) = schedule_followup_dest {
                self.schedule_pending_publication_followup(followup_dest);
            }
        }

        Ok(RecoveryActionResult {
            run_id: report.run_id,
            previous_phase: Some(report.previous_phase.as_str().to_string()),
            final_phase: report.final_phase.as_str().to_string(),
            restored_from_rollback: report.restored_from_rollback,
            restored_file_count: 0,
            removed_new_file_count: 0,
            total_local_books: evidence.map(|e| e.total_local_books).unwrap_or(0),
        })
    }

    pub fn rollback_recovery(&self, run_id: &str) -> AppResult<RecoveryActionResult> {
        let _backend = self.require_enabled_backend()?;
        let op_guard = self.try_begin_exclusive_op()?;

        // Validate canonical run ID, and for fresh rollback (`!= RollingBack`)
        // check backup integrity & staleness BEFORE stopping any healthy active
        // worker. For an already-interrupted `RollingBack` journal, delegate to
        // `execute_guarded_local_rollback` so stale `BeforeDbRestore` resets!
        let (db_rec, effective_phase) =
            self.validate_recovery_run_for_action(run_id, RecoveryActionKind::Rollback)?;

        let target_dest = db_rec.as_ref().and_then(|r| {
            let p = r.provider.as_ref()?;
            let a = r.account_id.as_ref()?;
            let l = LibraryId::parse(r.library_id.as_deref()?).ok()?;
            DestinationKey::new(p, a, l).ok()
        });

        let previous_phase = (effective_phase == RecoveryRunPhase::RollingBack)
            .then_some(RecoveryRunPhase::RollingBack);
        self.execute_guarded_local_rollback(run_id, target_dest, previous_phase, &op_guard)
    }

    pub fn cancel_recovery(&self, run_id: &str) -> AppResult<RecoveryActionResult> {
        let _backend = self.require_enabled_backend()?;
        let _op_guard = self.try_begin_exclusive_op()?;

        // Validate canonical run ID, contained directory, and pre-commit phase FIRST!
        let _ = self.validate_recovery_run_for_action(run_id, RecoveryActionKind::Cancel)?;
        self.clear_cached_handles();

        let phase = cancel_recovery_run(&self.db, run_id)
            .map_err(|e| sync_err(map_recovery_err_code(&e)))?;
        self.invalidate_evidence_cache();
        let evidence = self.get_local_evidence_cached(true).ok();
        self.emit_status_changed();
        Ok(RecoveryActionResult {
            run_id: run_id.to_string(),
            previous_phase: None,
            final_phase: phase.as_str().to_string(),
            restored_from_rollback: false,
            restored_file_count: 0,
            removed_new_file_count: 0,
            total_local_books: evidence.map(|e| e.total_local_books).unwrap_or(0),
        })
    }

    // -------------------------------------------------------------------------
    // 9. Pre-Reset Safety Hook (without expanding #276)
    // -------------------------------------------------------------------------

    /// Stop the background worker, cancel and await in-flight inspections/
    /// confirmations, invalidate all callbacks and cached handles, detach all
    /// local `sync_destinations` bindings, and revoke local persisted sync
    /// consent BEFORE any future local reset touches SQLite or local files.
    ///
    /// Fails closed if an active operation, active worker, or lingering worker
    /// thread from an earlier timeout fails to stop within `timeout`, or if
    /// durable detachment / run cancellation / secret deletion fails.
    /// Leaves ALL remote iCloud objects intact (zero remote deletes/tombstones).
    pub fn prepare_for_local_reset(&self, timeout: Duration) -> AppResult<LocalResetPrepReport> {
        let (_teardown_guard, mut invalidated) =
            self.begin_teardown_and_wait_for_active_ops(timeout)?;

        let worker_was_active = self.sync_worker.is_active();
        let stop_outcome = if worker_was_active {
            self.sync_worker
                .disconnect(timeout)
                .map_err(|e| sync_err(map_icloud_err_code(&e)))?
        } else {
            self.sync_worker.shutdown(timeout)
        };
        if stop_outcome == ShutdownOutcome::TimedOut || self.sync_worker.has_lingering_runtime() {
            return Err(sync_err("worker_stop_timeout"));
        }
        self.clear_active_resolved_container();

        let detached = {
            let now = chrono::Utc::now().timestamp_millis();
            let mut conn = self
                .db
                .conn
                .lock()
                .map_err(|_| sync_err("reset_prep_failed"))?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| sync_err("reset_prep_failed"))?;
            let changed = tx
                .execute(
                    "UPDATE sync_destinations
                     SET status = 'disconnected', is_active = 0, pause_reason = NULL, updated_at = ?1
                     WHERE status != 'disconnected' OR is_active != 0",
                    params![now],
                )
                .map_err(|_| sync_err("reset_prep_failed"))?;
            tx.execute(
                "UPDATE sync_recovery_runs
                 SET phase = 'cancelled', last_error = 'local_reset_prepared', updated_at = ?1
                 WHERE phase IN ('db_committed', 'publishing')",
                params![now],
            )
            .map_err(|_| sync_err("reset_prep_failed"))?;
            tx.commit().map_err(|_| sync_err("reset_prep_failed"))?;
            changed
        };

        self.secrets
            .delete_prefix(SECRET_CONSENT_PREFIX)
            .map_err(|_| sync_err("reset_prep_failed"))?;
        self.secrets
            .delete_prefix(SECRET_ACCOUNT_TOKEN_PREFIX)
            .map_err(|_| sync_err("reset_prep_failed"))?;
        self.secrets
            .delete_prefix(SECRET_LEGACY_RESET_PREFIX)
            .map_err(|_| sync_err("reset_prep_failed"))?;
        self.clear_pending_pub_pause_state();
        *self
            .startup_error_code
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.boot_resume_started.store(false, Ordering::Release);
        invalidated += self.clear_cached_handles();
        self.invalidate_evidence_cache();

        self.emit_status_changed();

        Ok(LocalResetPrepReport {
            worker_stopped: !self.sync_worker.is_active()
                && !self.sync_worker.has_lingering_runtime(),
            destinations_detached: detached,
            consent_cleared: true,
            preview_handles_invalidated: invalidated,
        })
    }

    // -------------------------------------------------------------------------
    // 10. Post-Fresh-Start Scoped Reset of Earlier iCloud Library (#395)
    // -------------------------------------------------------------------------

    /// Resolve the destination library ID for an explicit Fresh Start from this
    /// Mac, excluding any previously established library OR any destination
    /// with existing staged uploads / allocated writer generations.
    fn resolve_fresh_start_library_id(&self, opaque_account_id: &str) -> AppResult<LibraryId> {
        let lib_id = self.resolve_empty_discovery_library_id(opaque_account_id)?;
        let dest = DestinationKey::new(ICLOUD_PROVIDER_NAME, opaque_account_id, lib_id.clone())
            .map_err(|_| sync_err("invalid_destination"))?;
        let conn = self.db.reader();
        let has_any_staged_generation: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sync_staged_generations)",
                [],
                |r| r.get(0),
            )
            .map_err(|_| sync_err("recovery_failed"))?;
        if has_any_staged_generation {
            return Err(sync_err("other_destination_has_unresolved_stage"));
        }
        let has_staged_objects: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sync_staged_objects
                    WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                )",
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get(0),
            )
            .map_err(|_| sync_err("recovery_failed"))?;
        if has_staged_objects {
            return Err(sync_err("other_destination_has_unresolved_stage"));
        }
        let has_allocated_writer: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sync_destination_writers
                    WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                      AND (last_allocated_generation > 0 OR last_confirmed_generation > 0)
                )",
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get(0),
            )
            .map_err(|_| sync_err("recovery_failed"))?;
        if has_allocated_writer {
            return Err(sync_err("remote_library_missing"));
        }
        Ok(lib_id)
    }

    /// Load local originating-Mac provenance from `secrets.db`, or recover it
    /// from the active destination's validated on-disk `FreshStartFromMac`
    /// journal if the process quit between SQLite commit and writing the
    /// `secrets.db` record. Always respects persisted `"dismissed"` / `"revoked"`
    /// sentinels.
    fn recover_or_load_legacy_reset_origin(
        &self,
        dest: &DestinationKey,
    ) -> Option<PersistedLegacyResetOrigin> {
        if let Some(record) =
            load_verified_legacy_reset_origin(&self.secrets, &self.device.device_uuid, dest)
        {
            return Some(record);
        }
        let active = load_active_destination(&self.db).ok().flatten()?;
        if active.destination != *dest
            || active.status != DestinationStatus::Active
            || !active.is_active
        {
            return None;
        }
        let runs = load_recovery_runs(&self.db).ok()?;
        let latest = runs.iter().rev().find(|r| {
            !r.scenario.is_local_only()
                && r.provider.as_deref() == Some(dest.provider.as_str())
                && r.account_id.as_deref() == Some(dest.account_id.as_str())
                && r.library_id.as_deref() == Some(dest.library_id.as_str())
        })?;
        let journal = self.read_validated_disk_journal(&latest.run_id).ok()?;
        if journal.run_id != latest.run_id
            || journal.scenario != RecoveryScenario::FreshStartFromMac
            || !matches!(
                journal.phase,
                RecoveryRunPhase::DbCommitted
                    | RecoveryRunPhase::Publishing
                    | RecoveryRunPhase::Completed
            )
            || journal.provider.as_deref() != Some(dest.provider.as_str())
            || journal.account_id.as_deref() != Some(dest.account_id.as_str())
            || journal.library_id.as_deref() != Some(dest.library_id.as_str())
        {
            return None;
        }
        let recovered = PersistedLegacyResetOrigin {
            device_uuid: self.device.device_uuid.clone(),
            provider: dest.provider.clone(),
            account_id: dest.account_id.clone(),
            library_id: dest.library_id.as_str().to_string(),
            origin_run_id: latest.run_id.clone(),
            status: "verifying_upload".to_string(),
            total_files: 0,
            book_files: 0,
            cover_files: 0,
            record_files: 0,
            unreadable_files: 0,
            deleted_files: 0,
            remaining_files: 0,
            remaining_directories: 0,
            error_code: None,
            updated_at: chrono::Utc::now().timestamp_millis(),
        };
        let _ = save_persisted_legacy_reset_origin(&self.secrets, dest, &recovered);
        Some(recovered)
    }

    fn is_legacy_reset_verification_blocked(&self, dest: &DestinationKey) -> bool {
        self.legacy_reset_verification_blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            == Some(dest)
    }

    fn clear_legacy_reset_verification_block(&self, dest: &DestinationKey) {
        let mut guard = self
            .legacy_reset_verification_blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.as_ref() == Some(dest) {
            *guard = None;
        }
    }

    fn handle_failed_legacy_reset_verification(
        &self,
        dest: &DestinationKey,
        origin: &mut PersistedLegacyResetOrigin,
        err_code: &str,
    ) {
        if !matches!(
            err_code,
            "upload_not_verified" | "remote_library_missing" | "ambiguous_sibling_libraries"
        ) {
            return;
        }
        self.legacy_reset_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if matches!(origin.status.as_str(), "available" | "changed") {
            origin.status = "verifying_upload".to_string();
            origin.error_code = Some(err_code.to_string());
            origin.updated_at = chrono::Utc::now().timestamp_millis();
            let _ = save_persisted_legacy_reset_origin(&self.secrets, dest, origin);
        } else if origin.status == "incomplete" {
            // Preserve durable partial-deletion counts intact in secrets.db,
            // while suppressing ready/review UI until verification succeeds.
            *self
                .legacy_reset_verification_blocked
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(dest.clone());
        }
    }

    /// Invoked on `SyncWorker`'s thread right after a verified reconciliation
    /// pass (before emitting `sync:status-changed`) so a fresh start held in
    /// `verifying_upload` (or an `incomplete` reset blocked on re-verification)
    /// promotes automatically.
    fn on_worker_verified_pass(&self, dest: &DestinationKey, stop_flag: &AtomicBool) {
        if self.shutting_down.load(Ordering::Acquire)
            || stop_flag.load(Ordering::Acquire)
            || self.legacy_reset_in_progress.load(Ordering::Acquire)
        {
            return;
        }
        let Some(origin) = self.recover_or_load_legacy_reset_origin(dest) else {
            return;
        };
        let needs_recheck = origin.status == "verifying_upload"
            || (origin.status == "incomplete" && self.is_legacy_reset_verification_blocked(dest));
        if !needs_recheck {
            return;
        }
        let Ok(backend) = self.require_enabled_backend() else {
            return;
        };
        let _ = self.try_promote_verifying_legacy_reset(&backend, dest, stop_flag);
    }

    /// Strictly read-only review of the earlier Quill iCloud library after this
    /// Mac's fresh-start v2 upload has been verified.
    pub fn preview_legacy_reset(&self) -> AppResult<LegacyResetPreviewView> {
        let backend = self.require_enabled_backend()?;
        if self.legacy_reset_in_progress.load(Ordering::Acquire) {
            return Err(sync_err("legacy_reset_in_progress"));
        }
        let op_guard = self.try_begin_exclusive_op()?;
        let cancel = Arc::clone(&op_guard.cancel_flag);

        let active = load_active_destination(&self.db)
            .map_err(|_| sync_err("destination_not_bound"))?
            .filter(|d| {
                d.destination.provider == ICLOUD_PROVIDER_NAME
                    && d.status == DestinationStatus::Active
                    && d.is_active
            })
            .ok_or_else(|| sync_err("destination_not_bound"))?;
        if self.sync_worker.is_paused_for_account() {
            return Err(sync_err("account_mismatch"));
        }
        let dest = active.destination.clone();
        let worker_session_gen = self
            .sync_worker
            .active_binding_session_gen(&dest, active.binding_epoch);

        let mut origin = self
            .recover_or_load_legacy_reset_origin(&dest)
            .filter(|o| !o.is_terminal_hidden())
            .ok_or_else(|| sync_err("legacy_reset_not_eligible"))?;

        let _consent = verify_persisted_sync_consent(
            &self.secrets,
            &self.device.device_uuid,
            &dest,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let bound_token = load_bound_account_token(
            &self.secrets,
            backend.as_ref(),
            &dest.account_id,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let ro_consent = IcloudConsent::read_only_discovery();
        let resolved =
            self.resolve_container_for_legacy_reset(&backend, &dest, &ro_consent, &cancel)?;

        if let Err(err) = self.verify_remote_v2_upload_confirmed(
            &backend,
            &resolved,
            &bound_token,
            &dest,
            &cancel,
        ) {
            let err_str = err.to_string();
            if let Some(code) = err_str.strip_prefix("sync_error:") {
                if matches!(
                    code,
                    "upload_not_verified"
                        | "remote_library_missing"
                        | "ambiguous_sibling_libraries"
                ) {
                    self.handle_failed_legacy_reset_verification(&dest, &mut origin, code);
                    drop(op_guard);
                    if matches!(
                        code,
                        "remote_library_missing" | "ambiguous_sibling_libraries"
                    ) && self.sync_worker.is_active()
                    {
                        let _ = self.sync_worker.flush_now(Duration::from_secs(2), false);
                    }
                    self.emit_status_changed();
                }
            }
            return Err(err);
        }
        self.clear_legacy_reset_verification_block(&dest);

        let inventory = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            bound_token.as_ref(),
            Some(&self.local_dir),
            &cancel,
            DEFAULT_PROBE_TIMEOUT,
        )
        .map_err(|e| sync_err(e.error_code()))?;

        let local_books_count = self
            .get_local_evidence_cached(true)
            .map(|e| e.total_local_books)
            .unwrap_or(0);
        let now_ms = chrono::Utc::now().timestamp_millis();

        if inventory.is_empty() {
            if origin.status != "completed" {
                if origin.error_code.as_deref() == Some("legacy_reset_interrupted") {
                    origin.deleted_files = origin.total_files;
                }
                origin.status = "completed".to_string();
                origin.remaining_files = 0;
                origin.remaining_directories = 0;
                origin.book_files = 0;
                origin.cover_files = 0;
                origin.record_files = 0;
                origin.unreadable_files = 0;
                origin.error_code = None;
                origin.updated_at = now_ms;
                save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;
                self.emit_status_changed();
            }
            return Ok(LegacyResetPreviewView {
                reset_handle: String::new(),
                total_files: 0,
                book_files: 0,
                cover_files: 0,
                record_files: 0,
                unreadable_files: 0,
                legacy_dir_count: 0,
                local_books_count,
                already_empty: true,
            });
        }

        let reset_handle = format!("reset-{}", Uuid::new_v4());
        let view = LegacyResetPreviewView {
            reset_handle: reset_handle.clone(),
            total_files: inventory.total_files(),
            book_files: inventory.book_files,
            cover_files: inventory.cover_files,
            record_files: inventory.record_files,
            unreadable_files: inventory.unreadable_files,
            legacy_dir_count: inventory.directory_count(),
            local_books_count,
            already_empty: false,
        };

        self.store_legacy_reset_preview(
            &op_guard,
            reset_handle,
            StoredLegacyResetPreview {
                destination: dest.clone(),
                binding_epoch: active.binding_epoch,
                worker_session_gen,
                origin_run_id: origin.origin_run_id.clone(),
                observed_token: bound_token,
                inventory: inventory.clone(),
            },
        )?;

        origin.book_files = inventory.book_files;
        origin.cover_files = inventory.cover_files;
        origin.record_files = inventory.record_files;
        origin.unreadable_files = inventory.unreadable_files;
        origin.remaining_files = inventory.total_files();
        origin.remaining_directories = inventory.directory_count();
        if origin.status != "incomplete" {
            origin.status = "available".to_string();
            origin.total_files = inventory.total_files();
            origin.deleted_files = 0;
            origin.error_code = None;
        } else {
            if origin.error_code.as_deref() == Some("legacy_reset_interrupted") {
                origin.deleted_files = origin.total_files.saturating_sub(inventory.total_files());
            }
            origin.total_files = origin.deleted_files.saturating_add(inventory.total_files());
        }
        origin.updated_at = now_ms;
        save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;
        self.emit_status_changed();

        Ok(view)
    }

    pub fn cancel_legacy_reset_preview(&self, reset_handle: Option<String>) -> AppResult<()> {
        let mut guard = self
            .legacy_reset_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = reset_handle {
            guard.remove(&handle);
        } else {
            guard.clear();
        }
        Ok(())
    }

    /// Execute the separately confirmed scoped reset of the earlier Quill
    /// iCloud library using a single-use `reset_handle` minted by
    /// `preview_legacy_reset`.
    pub fn confirm_legacy_reset(&self, reset_handle: &str) -> AppResult<LegacyResetConfirmResult> {
        let backend = self.require_enabled_backend()?;
        if self
            .legacy_reset_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(sync_err("legacy_reset_in_progress"));
        }
        let _in_progress_guard = LegacyResetInProgressGuard {
            flag: Arc::clone(&self.legacy_reset_in_progress),
        };

        let op_guard = self.try_begin_exclusive_op()?;
        let cancel = Arc::clone(&op_guard.cancel_flag);

        // Consume the reset handle atomically so a stale or reused handle ALWAYS fails!
        let stored = {
            let mut guard = self
                .legacy_reset_previews
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .remove(reset_handle)
                .ok_or_else(|| sync_err("invalid_reset_handle"))?
        };

        let active = load_active_destination(&self.db)
            .map_err(|_| sync_err("destination_not_bound"))?
            .filter(|d| {
                d.destination == stored.destination
                    && d.status == DestinationStatus::Active
                    && d.is_active
            })
            .ok_or_else(|| sync_err("destination_not_bound"))?;
        if active.binding_epoch != stored.binding_epoch
            || self.sync_worker.is_paused_for_account()
            || stored
                .worker_session_gen
                .is_some_and(|g| !self.sync_worker.is_session_gen_still_valid(g))
        {
            return Err(sync_err("invalid_reset_handle"));
        }
        let dest = active.destination.clone();
        let expected_worker_session_gen = stored.worker_session_gen.or_else(|| {
            self.sync_worker
                .active_binding_session_gen(&dest, active.binding_epoch)
        });

        let mut origin = self
            .recover_or_load_legacy_reset_origin(&dest)
            .filter(|o| {
                o.origin_run_id == stored.origin_run_id
                    && !o.is_terminal_hidden()
                    && o.status != "verifying_upload"
            })
            .ok_or_else(|| sync_err("legacy_reset_not_eligible"))?;

        let upload_consent = verify_persisted_sync_consent(
            &self.secrets,
            &self.device.device_uuid,
            &dest,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let bound_token = load_bound_account_token(
            &self.secrets,
            backend.as_ref(),
            &dest.account_id,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if !bound_token.token_equals(stored.observed_token.as_ref()) {
            return Err(sync_err("account_mismatch"));
        }

        let resolved =
            self.resolve_container_for_legacy_reset(&backend, &dest, &upload_consent, &cancel)?;

        // Re-scan strictly read-only FIRST, then run confirm-time v2
        // verification right before fingerprint check & the first mutation so a
        // verified library/writer disappearing during the expensive legacy scan
        // fails closed with ZERO deletions!
        let fresh_inventory = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            bound_token.as_ref(),
            Some(&self.local_dir),
            &cancel,
            DEFAULT_PROBE_TIMEOUT,
        )
        .map_err(|e| sync_err(e.error_code()))?;

        let local_books_count = self
            .get_local_evidence_cached(true)
            .map(|e| e.total_local_books)
            .unwrap_or(0);

        let verified_v2 = match self.verify_remote_v2_upload_confirmed(
            &backend,
            &resolved,
            &bound_token,
            &dest,
            &cancel,
        ) {
            Ok(v) => v,
            Err(err) => {
                let err_str = err.to_string();
                if let Some(code) = err_str.strip_prefix("sync_error:") {
                    if matches!(
                        code,
                        "upload_not_verified"
                            | "remote_library_missing"
                            | "ambiguous_sibling_libraries"
                    ) {
                        self.handle_failed_legacy_reset_verification(&dest, &mut origin, code);
                        drop(op_guard);
                        drop(_in_progress_guard);
                        if matches!(
                            code,
                            "remote_library_missing" | "ambiguous_sibling_libraries"
                        ) && self.sync_worker.is_active()
                        {
                            let _ = self.sync_worker.flush_now(Duration::from_secs(2), false);
                        }
                        self.emit_status_changed();
                    }
                }
                return Err(err);
            }
        };
        self.clear_legacy_reset_verification_block(&dest);

        let now_ms = chrono::Utc::now().timestamp_millis();

        if fresh_inventory.inventory_fingerprint != stored.inventory.inventory_fingerprint {
            self.legacy_reset_previews
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            origin.status = "changed".to_string();
            origin.total_files = fresh_inventory.total_files();
            origin.book_files = fresh_inventory.book_files;
            origin.cover_files = fresh_inventory.cover_files;
            origin.record_files = fresh_inventory.record_files;
            origin.unreadable_files = fresh_inventory.unreadable_files;
            origin.remaining_files = fresh_inventory.total_files();
            origin.remaining_directories = fresh_inventory.directory_count();
            origin.error_code = Some("legacy_files_changed".to_string());
            origin.updated_at = now_ms;
            save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;
            drop(_in_progress_guard);
            self.emit_status_changed();
            return Ok(LegacyResetConfirmResult {
                status: "changed".to_string(),
                total_files: fresh_inventory.total_files(),
                deleted_files: 0,
                remaining_files: fresh_inventory.total_files(),
                local_books_count,
                error_code: Some("legacy_files_changed".to_string()),
            });
        }

        // Narrow live-binding/session guard passed into every deletion step AND
        // every coordinated delete accessor so an account pause / epoch bump
        // mid-deletion stops immediately before unlinking even if the token is
        // restored before the accessor returns.
        let binding_guard = || -> Result<(), LegacyResetError> {
            if self.shutting_down.load(Ordering::Acquire)
                || self.sync_worker.is_paused_for_account()
            {
                return Err(LegacyResetError::BindingInvalidated);
            }
            if let Some(expected_gen) = expected_worker_session_gen {
                if !self.sync_worker.is_session_gen_still_valid(expected_gen) {
                    return Err(LegacyResetError::BindingInvalidated);
                }
            }
            let cur = load_active_destination(&self.db)
                .map_err(|_| LegacyResetError::BindingInvalidated)?
                .ok_or(LegacyResetError::BindingInvalidated)?;
            if cur.destination != dest
                || cur.status != DestinationStatus::Active
                || !cur.is_active
                || cur.binding_epoch != stored.binding_epoch
            {
                return Err(LegacyResetError::BindingInvalidated);
            }
            Ok(())
        };
        binding_guard().map_err(|e| sync_err(e.error_code()))?;

        // Persist a durable `incomplete` crash-recovery marker BEFORE the very
        // first unlink so a process crash mid-deletion restores `incomplete`
        // (never stale `available` and never auto-resuming deletion). While this
        // process is actively deleting, `legacy_reset_in_progress` overlays
        // `"deleting"` in `get_status()` (Frame 10).
        let mut previous_origin = origin.clone();
        let was_incomplete_before = origin.status == "incomplete";
        let prior_deleted_files = if was_incomplete_before {
            origin.deleted_files
        } else {
            0
        };
        origin.status = "incomplete".to_string();
        origin.total_files = prior_deleted_files.saturating_add(stored.inventory.total_files());
        origin.deleted_files = prior_deleted_files;
        origin.remaining_files = stored.inventory.total_files();
        origin.remaining_directories = stored.inventory.directory_count();
        origin.book_files = stored.inventory.book_files;
        origin.cover_files = stored.inventory.cover_files;
        origin.record_files = stored.inventory.record_files;
        origin.unreadable_files = stored.inventory.unreadable_files;
        origin.error_code = Some("legacy_reset_interrupted".to_string());
        origin.updated_at = now_ms;
        save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;

        // Notify subscribers that deletion is actively in progress (Frame 10).
        self.emit_status_changed();

        let outcome = match execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            bound_token.as_ref(),
            Some(&self.local_dir),
            &cancel,
            &stored.inventory,
            Some(&verified_v2),
            Some(&binding_guard),
            DEFAULT_PROBE_TIMEOUT,
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                // `Err` is only returned when ZERO unlinks were executed
                // (preflight failure, binding/session invalidation before 1st
                // unlink, or verified v2 disappearing before 1st unlink), so
                // restore pre-deletion state and clear any cached reset handles.
                self.legacy_reset_previews
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                let _ = save_persisted_legacy_reset_origin(&self.secrets, &dest, &previous_origin);
                if matches!(err, LegacyResetError::VerifiedLibraryMissing) {
                    self.handle_failed_legacy_reset_verification(
                        &dest,
                        &mut previous_origin,
                        err.error_code(),
                    );
                }
                drop(_in_progress_guard);
                self.emit_status_changed();
                return Err(sync_err(err.error_code()));
            }
        };

        // Any remaining cached reset handles are now stale and must be cleared.
        self.legacy_reset_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        let now_after = chrono::Utc::now().timestamp_millis();
        let result = match outcome {
            LegacyResetExecutionOutcome::VerifiedComplete { removed_files, .. } => {
                let cumulative_deleted = prior_deleted_files.saturating_add(removed_files);
                origin.status = "completed".to_string();
                origin.total_files = cumulative_deleted;
                origin.deleted_files = cumulative_deleted;
                origin.remaining_files = 0;
                origin.remaining_directories = 0;
                origin.book_files = 0;
                origin.cover_files = 0;
                origin.record_files = 0;
                origin.unreadable_files = 0;
                origin.error_code = None;
                origin.updated_at = now_after;
                save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;
                LegacyResetConfirmResult {
                    status: "completed".to_string(),
                    total_files: cumulative_deleted,
                    deleted_files: cumulative_deleted,
                    remaining_files: 0,
                    local_books_count,
                    error_code: None,
                }
            }
            LegacyResetExecutionOutcome::Incomplete {
                removed_files,
                remaining_files,
                remaining_directories,
                post_inventory,
                error_code,
                ..
            } => {
                let cumulative_deleted = prior_deleted_files.saturating_add(removed_files);
                let effective_total = cumulative_deleted.saturating_add(remaining_files);
                origin.status = "incomplete".to_string();
                origin.total_files = effective_total;
                origin.deleted_files = cumulative_deleted;
                origin.remaining_files = remaining_files;
                origin.remaining_directories = remaining_directories;
                if let Some(ref post) = post_inventory {
                    origin.book_files = post.book_files;
                    origin.cover_files = post.cover_files;
                    origin.record_files = post.record_files;
                    origin.unreadable_files = post.unreadable_files;
                }
                origin.error_code = Some(error_code.clone());
                origin.updated_at = now_after;
                save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;
                if matches!(
                    error_code.as_str(),
                    "upload_not_verified"
                        | "remote_library_missing"
                        | "ambiguous_sibling_libraries"
                ) {
                    *self
                        .legacy_reset_verification_blocked
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(dest.clone());
                }
                LegacyResetConfirmResult {
                    status: "incomplete".to_string(),
                    total_files: effective_total,
                    deleted_files: cumulative_deleted,
                    remaining_files,
                    local_books_count,
                    error_code: Some(error_code),
                }
            }
        };

        drop(_in_progress_guard);
        self.emit_status_changed();
        Ok(result)
    }

    pub fn dismiss_legacy_reset(&self) -> AppResult<LibrarySyncStatusSnapshot> {
        let _backend = self.require_enabled_backend()?;
        let active = load_active_destination(&self.db)
            .map_err(|_| sync_err("destination_not_bound"))?
            .filter(|d| {
                d.destination.provider == ICLOUD_PROVIDER_NAME
                    && d.status == DestinationStatus::Active
                    && d.is_active
            })
            .ok_or_else(|| sync_err("destination_not_bound"))?;
        let dest = active.destination;
        let mut origin = load_verified_legacy_reset_origin(
            &self.secrets,
            &self.device.device_uuid,
            &dest,
        )
        .filter(|o| !o.is_terminal_hidden())
        .ok_or_else(|| sync_err("legacy_reset_not_eligible"))?;
        if origin.status != "completed" {
            return Err(sync_err("legacy_reset_not_completed"));
        }
        origin.status = "dismissed".to_string();
        origin.updated_at = chrono::Utc::now().timestamp_millis();
        save_persisted_legacy_reset_origin(&self.secrets, &dest, &origin)?;
        self.emit_status_changed();
        self.get_status()
    }

    fn record_fresh_start_origin(
        &self,
        dest: &DestinationKey,
        run_id: &str,
        error_code: Option<String>,
    ) -> AppResult<()> {
        let record = PersistedLegacyResetOrigin {
            device_uuid: self.device.device_uuid.clone(),
            provider: dest.provider.clone(),
            account_id: dest.account_id.clone(),
            library_id: dest.library_id.as_str().to_string(),
            origin_run_id: run_id.to_string(),
            status: "verifying_upload".to_string(),
            total_files: 0,
            book_files: 0,
            cover_files: 0,
            record_files: 0,
            unreadable_files: 0,
            deleted_files: 0,
            remaining_files: 0,
            remaining_directories: 0,
            error_code,
            updated_at: chrono::Utc::now().timestamp_millis(),
        };
        save_persisted_legacy_reset_origin(&self.secrets, dest, &record)
    }

    fn resolve_container_for_legacy_reset(
        &self,
        backend: &Arc<SyncBackend>,
        dest: &DestinationKey,
        consent: &IcloudConsent,
        cancel: &AtomicBool,
    ) -> AppResult<ResolvedIcloudContainer> {
        if self.sync_worker.is_active() {
            let cached = self
                .active_resolved_container
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|(d, _)| d == dest)
                .map(|(_, r)| r.clone());
            if let Some(resolved) = cached {
                backend
                    .ensure_metadata_gathered(resolved.root(), cancel, DEFAULT_PROBE_TIMEOUT)
                    .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
                return Ok(resolved);
            }
        }
        let is_dev = self.resolve_is_dev_flag(backend);
        self.resolve_and_gather(backend.as_ref(), is_dev, consent, cancel)
    }

    /// Independently verify THIS Mac's confirmed publication in iCloud:
    /// - active destination matches `dest`, zero pending publication run, zero
    ///   unconfirmed staged objects,
    /// - this Mac's own durable confirmed writer receipt (`sync_destination_writers`:
    ///   `last_confirmed_generation >= 1`, `last_confirmed_manifest_key`,
    ///   `last_confirmed_manifest_digest`) is reconstructed in iCloud with
    ///   exact generation, key, and confirmed manifest digest (rejecting
    ///   missing/regressed/tampered origin writer even when a peer writer
    ///   shares the same book IDs!),
    /// - every local book original verifies cleanly on disk, matches the
    ///   reconstructed remote library's `ContentRef` (digest + byte_length),
    ///   and its remote blob (and verified cover blob, if any) is `Confirmed`
    ///   in iCloud with matching bytes.
    fn verify_remote_v2_upload_confirmed(
        &self,
        backend: &Arc<SyncBackend>,
        resolved: &ResolvedIcloudContainer,
        bound_token: &Arc<dyn OpaqueAccountToken>,
        dest: &DestinationKey,
        cancel: &AtomicBool,
    ) -> AppResult<RequiredV2Presence> {
        if cancel.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
            return Err(sync_err("cancelled"));
        }
        self.verify_destination_isolation(dest)?;
        let _active = load_active_destination(&self.db)
            .map_err(|_| sync_err("destination_not_bound"))?
            .filter(|d| {
                d.destination == *dest
                    && d.status == DestinationStatus::Active
                    && d.is_active
            })
            .ok_or_else(|| sync_err("destination_not_bound"))?;

        if self.find_pending_publication_run(dest)?.is_some() {
            return Err(sync_err("upload_not_verified"));
        }

        let (unconfirmed_staged, local_writer_id) = {
            let conn = self.db.reader();
            let unconfirmed: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sync_staged_objects
                     WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                       AND upload_state != 'confirmed'",
                    params![dest.provider, dest.account_id, dest.library_id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            let local_state = load_local_state_opt_on(&conn)
                .map_err(|_| sync_err("upload_not_verified"))?
                .ok_or_else(|| sync_err("upload_not_verified"))?;
            (unconfirmed, local_state.writer_id)
        };
        if unconfirmed_staged > 0 {
            return Err(sync_err("upload_not_verified"));
        }

        let writer_rec = load_destination_writer(&self.db, dest, local_writer_id)
            .map_err(|_| sync_err("upload_not_verified"))?
            .ok_or_else(|| sync_err("upload_not_verified"))?;
        if writer_rec.last_confirmed_generation == 0 {
            return Err(sync_err("upload_not_verified"));
        }
        let expected_manifest_key = writer_rec
            .last_confirmed_manifest_key
            .ok_or_else(|| sync_err("upload_not_verified"))?;
        let expected_manifest_digest = writer_rec
            .last_confirmed_manifest_digest
            .ok_or_else(|| sync_err("upload_not_verified"))?;

        // Independently verify every local book original on disk and capture
        // exact expected local `ContentRef` digests & byte lengths.
        let local_inv =
            inventory_local_library(&self.db).map_err(|_| sync_err("upload_not_verified"))?;
        if local_inv.library.books.is_empty() {
            return Err(sync_err("upload_not_verified"));
        }
        for local_book in local_inv.library.books.values() {
            if local_book.file_asset.content_ref().is_none() {
                return Err(sync_err("upload_not_verified"));
            }
        }

        let live_token = backend
            .current_account_token()
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?
            .ok_or_else(|| sync_err("account_signed_out"))?;
        if !live_token.token_equals(bound_token.as_ref()) {
            return Err(sync_err("account_mismatch"));
        }

        let inspector = ReadOnlyIcloudInspector::new(
            Arc::clone(backend),
            resolved.clone(),
            Arc::clone(bound_token),
            Arc::new(AtomicBool::new(cancel.load(Ordering::Acquire))),
            DEFAULT_MIN_FREE_SPACE_BYTES,
        )
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;

        let discovery = inspector
            .discover_container(DEFAULT_PROBE_TIMEOUT)
            .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
        if !discovery.listing_complete {
            return Err(sync_err("incomplete_discovery"));
        }
        if discovery.v2_libraries.len() > 1 {
            return Err(sync_err("ambiguous_sibling_libraries"));
        }
        if discovery.v2_libraries.is_empty()
            || discovery.v2_libraries[0].library_id != dest.library_id
        {
            return Err(sync_err("remote_library_missing"));
        }

        let ro_provider = inspector.read_only_provider(dest.library_id.clone(), false);
        let lib_prefix = ObjectKey::library_prefix(&dest.library_id);
        let (remote_state, scans) = reconstruct_library_view_with_mode(
            &ro_provider,
            &dest.library_id,
            Some(ProtectionMode::ProviderManaged),
        )
        .map_err(|_| sync_err("upload_not_verified"))?;

        if scans.is_empty()
            || ro_provider.unresolved_discovery_reason(&lib_prefix).is_some()
            || ro_provider.has_unresolved_placeholders(&lib_prefix)
            || ro_provider.has_unconfirmed_objects(&lib_prefix)
        {
            return Err(sync_err("upload_not_verified"));
        }

        for scan in scans.values() {
            let Some(ref selected) = scan.selected else {
                return Err(sync_err("upload_not_verified"));
            };
            if !scan.skipped_incomplete.is_empty() {
                return Err(sync_err("upload_not_verified"));
            }
            let manifest_key = selected
                .manifest
                .object_key()
                .map_err(|_| sync_err("upload_not_verified"))?;
            match ro_provider.confirmation_status(&manifest_key) {
                Ok(ConfirmationStatus::Confirmed { .. }) => {}
                _ => return Err(sync_err("upload_not_verified")),
            }
        }

        // Require THIS Mac's exact confirmed writer generation, manifest key,
        // and manifest SHA-256 digest to be present and confirmed in iCloud!
        let own_scan = scans
            .get(&local_writer_id)
            .ok_or_else(|| sync_err("upload_not_verified"))?;
        let own_selected = own_scan
            .selected
            .as_ref()
            .ok_or_else(|| sync_err("upload_not_verified"))?;
        if own_selected.manifest.generation != writer_rec.last_confirmed_generation {
            return Err(sync_err("upload_not_verified"));
        }
        let own_manifest_key = own_selected
            .manifest
            .object_key()
            .map_err(|_| sync_err("upload_not_verified"))?;
        if own_manifest_key != expected_manifest_key {
            return Err(sync_err("upload_not_verified"));
        }
        match ro_provider.confirmation_status(&expected_manifest_key) {
            Ok(ConfirmationStatus::Confirmed { meta })
                if meta.digest == expected_manifest_digest => {}
            _ => return Err(sync_err("upload_not_verified")),
        }

        // Match every local verified book original (and cover, if verified)
        // against the reconstructed remote library AND confirmed remote blobs!
        let remote_proj = remote_state.project();
        if remote_proj.books.is_empty() {
            return Err(sync_err("upload_not_verified"));
        }
        for (book_id, local_book) in &local_inv.library.books {
            let local_file_ref = local_book
                .file_asset
                .content_ref()
                .ok_or_else(|| sync_err("upload_not_verified"))?;
            let remote_bp = remote_proj
                .books
                .get(book_id)
                .ok_or_else(|| sync_err("upload_not_verified"))?;
            if remote_bp.file_ref != *local_file_ref {
                return Err(sync_err("upload_not_verified"));
            }
            let local_digest = Sha256Digest::parse_canonical(&local_file_ref.digest)
                .map_err(|_| sync_err("upload_not_verified"))?;
            let blob_key = ObjectKey::blob(dest.library_id.clone(), local_digest.clone());
            match ro_provider.confirmation_status(&blob_key) {
                Ok(ConfirmationStatus::Confirmed { meta })
                    if meta.byte_length == local_file_ref.byte_length
                        && meta.digest == local_digest => {}
                _ => return Err(sync_err("upload_not_verified")),
            }
            if let Some(local_cover_ref) = local_book
                .cover_asset
                .as_ref()
                .and_then(|c| c.content_ref())
            {
                if remote_bp.cover_ref.as_ref() != Some(local_cover_ref) {
                    return Err(sync_err("upload_not_verified"));
                }
                let c_digest = Sha256Digest::parse_canonical(&local_cover_ref.digest)
                    .map_err(|_| sync_err("upload_not_verified"))?;
                let cover_key = ObjectKey::blob(dest.library_id.clone(), c_digest.clone());
                match ro_provider.confirmation_status(&cover_key) {
                    Ok(ConfirmationStatus::Confirmed { meta })
                        if meta.byte_length == local_cover_ref.byte_length
                            && meta.digest == c_digest => {}
                    _ => return Err(sync_err("upload_not_verified")),
                }
            }
        }

        Ok(RequiredV2Presence {
            library_id: dest.library_id.as_str().to_string(),
            manifest_rel_path: format!("Documents/{}", expected_manifest_key.as_str()),
        })
    }

    fn promote_legacy_reset_if_upload_verified(
        &self,
        backend: &Arc<SyncBackend>,
        resolved: &ResolvedIcloudContainer,
        bound_token: &Arc<dyn OpaqueAccountToken>,
        dest: &DestinationKey,
        cancel: &AtomicBool,
    ) -> AppResult<()> {
        let Some(mut origin) = self.recover_or_load_legacy_reset_origin(dest) else {
            return Ok(());
        };
        let is_blocked_incomplete =
            origin.status == "incomplete" && self.is_legacy_reset_verification_blocked(dest);
        if origin.status != "verifying_upload" && !is_blocked_incomplete {
            return Ok(());
        }
        if self
            .verify_remote_v2_upload_confirmed(backend, resolved, bound_token, dest, cancel)
            .is_err()
        {
            return Ok(());
        }
        self.clear_legacy_reset_verification_block(dest);
        if is_blocked_incomplete {
            return Ok(());
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        match scan_legacy_reset_inventory(
            backend.as_ref(),
            resolved,
            bound_token.as_ref(),
            Some(&self.local_dir),
            cancel,
            DEFAULT_PROBE_TIMEOUT,
        ) {
            Ok(inv) => {
                if inv.is_empty() {
                    origin.status = "dismissed".to_string();
                    origin.total_files = 0;
                    origin.book_files = 0;
                    origin.cover_files = 0;
                    origin.record_files = 0;
                    origin.unreadable_files = 0;
                    origin.remaining_files = 0;
                    origin.remaining_directories = 0;
                    origin.error_code = None;
                } else {
                    origin.status = "available".to_string();
                    origin.total_files = inv.total_files();
                    origin.book_files = inv.book_files;
                    origin.cover_files = inv.cover_files;
                    origin.record_files = inv.record_files;
                    origin.unreadable_files = inv.unreadable_files;
                    origin.remaining_files = inv.total_files();
                    origin.remaining_directories = inv.directory_count();
                    origin.deleted_files = 0;
                    origin.error_code = None;
                }
                origin.updated_at = now_ms;
                save_persisted_legacy_reset_origin(&self.secrets, dest, &origin)?;
            }
            Err(err) => {
                let code = err.error_code();
                if matches!(code, "unsafe_legacy_path" | "uncertain_legacy_ownership") {
                    origin.status = "available".to_string();
                    origin.error_code = Some(code.to_string());
                    origin.updated_at = now_ms;
                    save_persisted_legacy_reset_origin(&self.secrets, dest, &origin)?;
                }
            }
        }
        Ok(())
    }

    /// Read-only recovery refresh after a process crash mid-deletion: refreshes
    /// exact remaining file/directory counts from iCloud without auto-deleting
    /// a single file.
    fn refresh_interrupted_legacy_reset_if_needed(
        &self,
        backend: &Arc<SyncBackend>,
        resolved: &ResolvedIcloudContainer,
        bound_token: &Arc<dyn OpaqueAccountToken>,
        dest: &DestinationKey,
        cancel: &AtomicBool,
    ) -> AppResult<()> {
        let Some(mut origin) =
            load_verified_legacy_reset_origin(&self.secrets, &self.device.device_uuid, dest)
        else {
            return Ok(());
        };
        if origin.status != "incomplete"
            || origin.error_code.as_deref() != Some("legacy_reset_interrupted")
        {
            return Ok(());
        }
        let Ok(inv) = scan_legacy_reset_inventory(
            backend.as_ref(),
            resolved,
            bound_token.as_ref(),
            Some(&self.local_dir),
            cancel,
            DEFAULT_PROBE_TIMEOUT,
        ) else {
            return Ok(());
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        if inv.is_empty() {
            origin.status = "completed".to_string();
            origin.deleted_files = origin.total_files;
            origin.remaining_files = 0;
            origin.remaining_directories = 0;
            origin.book_files = 0;
            origin.cover_files = 0;
            origin.record_files = 0;
            origin.unreadable_files = 0;
            origin.error_code = None;
        } else {
            origin.remaining_files = inv.total_files();
            origin.remaining_directories = inv.directory_count();
            origin.deleted_files = origin.total_files.saturating_sub(inv.total_files());
            origin.total_files = origin.deleted_files.saturating_add(inv.total_files());
            origin.book_files = inv.book_files;
            origin.cover_files = inv.cover_files;
            origin.record_files = inv.record_files;
            origin.unreadable_files = inv.unreadable_files;
        }
        origin.updated_at = now_ms;
        save_persisted_legacy_reset_origin(&self.secrets, dest, &origin)
    }

    fn try_promote_verifying_legacy_reset(
        &self,
        backend: &Arc<SyncBackend>,
        dest: &DestinationKey,
        cancel: &AtomicBool,
    ) -> AppResult<()> {
        let Some(origin) = self.recover_or_load_legacy_reset_origin(dest) else {
            return Ok(());
        };
        if origin.status != "verifying_upload"
            && !(origin.status == "incomplete" && self.is_legacy_reset_verification_blocked(dest))
        {
            return Ok(());
        }
        let Ok(bound_token) =
            load_bound_account_token(&self.secrets, backend.as_ref(), &dest.account_id)
        else {
            return Ok(());
        };
        let ro_consent = IcloudConsent::read_only_discovery();
        let Ok(resolved) =
            self.resolve_container_for_legacy_reset(backend, dest, &ro_consent, cancel)
        else {
            return Ok(());
        };
        self.promote_legacy_reset_if_upload_verified(backend, &resolved, &bound_token, dest, cancel)
    }

    /// Count how many current local books (strictly book `file_ref` digests,
    /// excluding cover blobs) have confirmed blobs in `sync_known_remote_blobs`
    /// or `sync_staged_objects` for `dest`. Purely local SQLite read!
    fn count_confirmed_local_books_on_dest(
        &self,
        dest: &DestinationKey,
        total_local_books: usize,
    ) -> usize {
        let Ok(replica) = load_replica_state(&self.db) else {
            return 0;
        };
        let proj = replica.project();
        if proj.books.is_empty() {
            return 0;
        }
        let conn = self.db.reader();
        let mut confirmed_digests = BTreeSet::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT digest FROM sync_known_remote_blobs
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
             UNION
             SELECT digest FROM sync_staged_objects
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND object_kind = 'blob' AND upload_state = 'confirmed'",
        ) {
            if let Ok(rows) = stmt.query_map(
                params![dest.provider, dest.account_id, dest.library_id.as_str()],
                |r| r.get::<_, String>(0),
            ) {
                for digest in rows.flatten() {
                    confirmed_digests.insert(digest);
                }
            }
        }
        proj.books
            .values()
            .filter(|bp| confirmed_digests.contains(&bp.file_ref.digest))
            .count()
            .min(total_local_books)
    }

    fn store_legacy_reset_preview(
        &self,
        op_guard: &ExclusiveOpGuard,
        reset_handle: String,
        stored: StoredLegacyResetPreview,
    ) -> AppResult<()> {
        let state = self.op_sync.0.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutting_down.load(Ordering::Acquire)
            || state.teardown_in_progress
            || state.generation != op_guard.generation
            || op_guard.cancel_flag.load(Ordering::Acquire)
            || op_guard.cancel_token.is_cancelled()
        {
            return Err(sync_err("cancelled"));
        }
        let mut guard = self
            .legacy_reset_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_CACHED_HANDLES {
            guard.clear();
        }
        guard.insert(reset_handle, stored);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    /// Atomically verify that `op_guard` was NOT cancelled / superseded by
    /// teardown before inserting a new inspection handle.
    fn store_inspection(
        &self,
        op_guard: &ExclusiveOpGuard,
        insp: StoredInspection,
    ) -> AppResult<String> {
        let state = self.op_sync.0.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutting_down.load(Ordering::Acquire)
            || state.teardown_in_progress
            || state.generation != op_guard.generation
            || op_guard.cancel_flag.load(Ordering::Acquire)
            || op_guard.cancel_token.is_cancelled()
        {
            return Err(sync_err("cancelled"));
        }
        let handle = format!("insp-{}", Uuid::new_v4());
        let mut guard = self.inspections.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_CACHED_HANDLES {
            guard.clear();
        }
        guard.insert(handle.clone(), insp);
        Ok(handle)
    }

    /// Atomically verify that `op_guard` was NOT cancelled / superseded by
    /// teardown before inserting a new preview handle.
    fn store_preview(
        &self,
        op_guard: &ExclusiveOpGuard,
        preview_handle: String,
        stored: StoredPreview,
    ) -> AppResult<()> {
        let state = self.op_sync.0.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutting_down.load(Ordering::Acquire)
            || state.teardown_in_progress
            || state.generation != op_guard.generation
            || op_guard.cancel_flag.load(Ordering::Acquire)
            || op_guard.cancel_token.is_cancelled()
        {
            return Err(sync_err("cancelled"));
        }
        let mut guard = self.previews.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_CACHED_HANDLES {
            guard.clear();
        }
        guard.insert(preview_handle, stored);
        Ok(())
    }

    fn resolve_opaque_account_id_read_only(
        &self,
        backend: &SyncBackend,
        live_token: &dyn OpaqueAccountToken,
    ) -> String {
        let existing_accounts: Vec<String> = {
            let conn = self.db.reader();
            conn.prepare(
                "SELECT DISTINCT account_id FROM sync_destinations
                 WHERE provider = ?1 ORDER BY updated_at DESC",
            )
            .and_then(|mut stmt| {
                stmt.query_map(params![ICLOUD_PROVIDER_NAME], |r| r.get(0))?
                    .collect::<Result<Vec<String>, _>>()
            })
            .unwrap_or_default()
        };
        for acct_id in existing_accounts {
            if let Ok(bound) = load_bound_account_token(&self.secrets, backend, &acct_id) {
                if live_token.token_equals(bound.as_ref()) {
                    return acct_id;
                }
            }
        }
        format!("icloud-acct-{}", Uuid::new_v4())
    }

    fn load_local_entity_lookup(&self) -> LocalEntityLookup {
        let conn = self.db.reader();
        let books = conn
            .prepare("SELECT id, title, author FROM books")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| {
                    let id: String = r.get(0)?;
                    let title: String = r.get(1)?;
                    let author: String = r.get(2)?;
                    Ok((id, (title, (!author.trim().is_empty()).then_some(author))))
                })?
                .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        let highlight_book = conn
            .prepare("SELECT id, book_id FROM highlights")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        let bookmark_book = conn
            .prepare("SELECT id, book_id FROM bookmarks")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        let vocab_meta = conn
            .prepare("SELECT id, book_id, word FROM vocab_words")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                    ))
                })?
                .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        let collection_name = conn
            .prepare("SELECT id, name FROM collections")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        let chat_meta = conn
            .prepare("SELECT id, book_id, title FROM chats")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                    ))
                })?
                .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        let chat_msg_chat = conn
            .prepare("SELECT id, chat_id FROM chat_messages")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default();

        LocalEntityLookup {
            books,
            highlight_book,
            bookmark_book,
            vocab_meta,
            collection_name,
            chat_meta,
            chat_msg_chat,
        }
    }

    fn emit_single_book_refresh(&self, book_id: &str) {
        let payload = AffectedIdsEventPayload {
            book_ids: vec![book_id.to_string()],
            highlight_ids: Vec::new(),
            bookmark_ids: Vec::new(),
            vocab_ids: Vec::new(),
            collection_ids: Vec::new(),
            chat_ids: Vec::new(),
            cover_book_ids: Vec::new(),
            book_file_ids: Vec::new(),
        };
        self.host.emit_json(SYNC_LIBRARY_UPDATED_EVENT, &payload);
    }

    fn emit_library_refresh_all_books(&self) {
        let book_ids: Vec<String> = {
            let conn = self.db.reader();
            conn.prepare("SELECT id FROM books ORDER BY id ASC")
                .and_then(|mut stmt| {
                    stmt.query_map([], |r| r.get(0))?
                        .collect::<Result<Vec<String>, _>>()
                })
                .unwrap_or_default()
        };
        let payload = AffectedIdsEventPayload {
            book_ids: book_ids.clone(),
            highlight_ids: Vec::new(),
            bookmark_ids: Vec::new(),
            vocab_ids: Vec::new(),
            collection_ids: Vec::new(),
            chat_ids: Vec::new(),
            cover_book_ids: book_ids.clone(),
            book_file_ids: book_ids,
        };
        self.host.emit_json(SYNC_LIBRARY_UPDATED_EVENT, &payload);
    }
}

// -----------------------------------------------------------------------------
// Pure Formatting / Classification Helpers
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn classify_connected_ui_state(
    worker_state: WorkerState,
    verified_complete: bool,
    error_code: Option<&str>,
    pending_uploads: usize,
    pending_downloads: usize,
    has_siblings: bool,
    has_low_space_download: bool,
    has_last_verified_sync: bool,
) -> &'static str {
    if worker_state == WorkerState::PausedAccountMismatch {
        return "paused_account_mismatch";
    }
    if worker_state == WorkerState::PausedUnsupported {
        return "paused_unsupported";
    }
    if worker_state == WorkerState::AmbiguousSiblings || has_siblings {
        return "paused_siblings";
    }
    if has_low_space_download || error_code == Some("low_disk_space") {
        return "paused_low_space";
    }
    match error_code {
        Some("quota_exceeded") => return "paused_quota",
        Some("offline") => return "paused_offline",
        Some("container_unavailable")
        | Some("account_signed_out")
        | Some("permission_denied") => return "paused_unavailable",
        Some("account_mismatch") => return "paused_account_mismatch",
        Some("ambiguous_sibling_libraries") => return "paused_siblings",
        Some("remote_format_unsupported") => return "paused_unsupported",
        Some("incomplete_discovery")
        | Some("remote_library_missing")
        | Some("format_error")
        | Some("verification_failed")
        | Some("unresolved_conflict")
        | Some("coordinator_failed") => return "paused_verification",
        _ => {}
    }
    match worker_state {
        WorkerState::Syncing => "syncing",
        WorkerState::PendingConfirmation => "pending_confirmation",
        WorkerState::Idle => {
            if verified_complete && pending_uploads == 0 && pending_downloads == 0 {
                "up_to_date"
            } else if pending_uploads > 0 || pending_downloads > 0 {
                "pending_confirmation"
            } else if has_last_verified_sync {
                "up_to_date"
            } else {
                "syncing"
            }
        }
        WorkerState::Error => "error",
        WorkerState::Disabled | WorkerState::Disconnected => {
            if pending_uploads > 0 || pending_downloads > 0 {
                "pending_confirmation"
            } else if has_last_verified_sync {
                "up_to_date"
            } else {
                "pending_confirmation"
            }
        }
        WorkerState::AmbiguousSiblings => "paused_siblings",
        WorkerState::PausedAccountMismatch => "paused_account_mismatch",
        WorkerState::PausedUnsupported => "paused_unsupported",
    }
}

fn classify_download_error_code(err_lower: &str) -> &'static str {
    if err_lower.contains("low_disk_space") || err_lower.contains("enospc") {
        "low_disk_space"
    } else if err_lower.contains("offline") {
        "offline"
    } else if err_lower.contains("digest")
        || err_lower.contains("corrupt")
        || err_lower.contains("verify")
        || err_lower.contains("length")
        || err_lower.contains("sqlite")
        || err_lower.contains("invalid")
    {
        "verification_failed"
    } else if err_lower.contains("placeholder") || err_lower.contains("unavailable") {
        "unavailable"
    } else {
        "retry_required"
    }
}

fn lookup_book_title_author(
    book_id: &str,
    preview: &RecoveryPreview,
    local_meta: &HashMap<String, (String, Option<String>)>,
) -> (String, Option<String>) {
    if let Some(bp) = preview.projected_preview.books.get(book_id) {
        let title = bp
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .or_else(|| local_meta.get(book_id).map(|(t, _)| t.clone()))
            .unwrap_or_else(|| book_id.to_string());
        let author = bp
            .author
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .or_else(|| local_meta.get(book_id).and_then(|(_, a)| a.clone()));
        return (title, author);
    }
    if let Some((title, author)) = local_meta.get(book_id) {
        return (title.clone(), author.clone());
    }
    (book_id.to_string(), None)
}

fn extract_progress_percent(summary: &str) -> Option<u8> {
    let pct_pos = summary.find('%')?;
    let prefix = &summary[..pct_pos];
    let digits: String = prefix
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let val: u8 = digits.parse().ok()?;
    (val <= 100).then_some(val)
}

fn extract_reading_status(summary: &str) -> Option<String> {
    let first = summary.split_whitespace().next()?;
    match first {
        "unread" | "reading" | "finished" => Some(first.to_string()),
        _ => None,
    }
}

struct LocalEntityLookup {
    books: HashMap<String, (String, Option<String>)>,
    highlight_book: HashMap<String, String>,
    bookmark_book: HashMap<String, String>,
    vocab_meta: HashMap<String, (String, String)>,
    collection_name: HashMap<String, String>,
    chat_meta: HashMap<String, (String, String)>,
    chat_msg_chat: HashMap<String, String>,
}

/// Parse ONLY Rust `format!("{:?}", Option<String>)` (used exclusively by
/// `planner.rs` for `SyncDomain::Highlights` `note`). Preserves literal user
/// text such as `Some("None")` as `"None"`!
fn parse_rust_option_string_debug(raw: &str) -> (String, &'static str) {
    let trimmed = raw.trim();
    if trimmed == "None" {
        return (String::new(), "empty");
    }
    if let Some(inner) = trimmed.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
        if let Ok(unescaped) = serde_json::from_str::<String>(inner) {
            return if unescaped.is_empty() {
                (String::new(), "empty")
            } else {
                (unescaped, "literal")
            };
        }
        let stripped = inner.trim_matches('"').to_string();
        return if stripped.is_empty() {
            (String::new(), "empty")
        } else {
            (stripped, "literal")
        };
    }
    if raw.is_empty() {
        (String::new(), "empty")
    } else {
        (raw.to_string(), "literal")
    }
}

fn format_conflict_value_field(
    raw: &str,
    item: &ConflictItem,
    is_local: bool,
) -> (String, &'static str) {
    if item.kind == ConflictKind::AnchorMismatch {
        return (String::new(), "anchor_mismatch");
    }
    if item.kind == ConflictKind::DeletedInBaselineWithLocalEdit {
        return if is_local {
            (String::new(), "kept_with_local_edits")
        } else {
            (String::new(), "deleted_in_icloud")
        };
    }
    if item.domain == SyncDomain::ReadingStates {
        let status = extract_reading_status(raw);
        let pct = extract_progress_percent(raw);
        let formatted = match (status, pct) {
            (Some(s), Some(p)) => format!("{s} {p}%"),
            (None, Some(p)) => format!("{p}%"),
            (Some(s), None) => s,
            (None, None) => String::new(),
        };
        return (formatted, "reading_state");
    }
    if item.domain == SyncDomain::Highlights && item.field.as_deref() == Some("note") {
        return parse_rust_option_string_debug(raw);
    }
    if item.domain == SyncDomain::Chats && item.field.as_deref() == Some("pinned") {
        return match raw.trim() {
            "true" => (String::new(), "pinned"),
            "false" => (String::new(), "unpinned"),
            _ => (raw.to_string(), "literal"),
        };
    }
    if item.domain == SyncDomain::VocabWords && item.field.as_deref() == Some("schedule") {
        // Planner produces `"{mastery} reviews={review_count}"` -> serialize
        // as `"{mastery}|{review_count}"` so UI formats localized labels!
        let mut parts = raw.split_whitespace();
        if let (Some(mastery), Some(rev_tok)) = (parts.next(), parts.next()) {
            if let Some(cnt) = rev_tok.strip_prefix("reviews=") {
                return (format!("{mastery}|{cnt}"), "vocab_schedule");
            }
        }
    }
    // Literal user values (book title/author/description/genre, collection name,
    // chat title, highlight color, etc.) MUST be preserved verbatim — never strip
    // literal strings like `"None"`!
    if raw.is_empty() {
        (String::new(), "empty")
    } else {
        (raw.to_string(), "literal")
    }
}

fn resolve_conflict_context(
    item: &ConflictItem,
    preview: &RecoveryPreview,
    lookup: &LocalEntityLookup,
) -> (Option<String>, Option<String>, Option<String>) {
    match item.domain {
        SyncDomain::Books | SyncDomain::ReadingStates => {
            let (t, a) = lookup_book_title_author(&item.entity_id, preview, &lookup.books);
            (Some(t), a, None)
        }
        SyncDomain::Highlights => {
            if let Some(bid) = lookup.highlight_book.get(&item.entity_id) {
                let (t, a) = lookup_book_title_author(bid, preview, &lookup.books);
                (Some(t), a, None)
            } else {
                (None, None, None)
            }
        }
        SyncDomain::Bookmarks => {
            let book_id = preview
                .projected_preview
                .bookmarks
                .get(&item.entity_id)
                .map(|b| b.book_id.as_str())
                .or_else(|| lookup.bookmark_book.get(&item.entity_id).map(String::as_str));
            if let Some(bid) = book_id {
                let (t, a) = lookup_book_title_author(bid, preview, &lookup.books);
                (Some(t), a, None)
            } else {
                (None, None, None)
            }
        }
        SyncDomain::VocabWords => {
            if let Some(v) = preview.projected_preview.vocab_words.get(&item.entity_id) {
                let (t, a) = lookup_book_title_author(&v.book_id, preview, &lookup.books);
                (Some(t), a, Some(v.word.clone()))
            } else if let Some((bid, word)) = lookup.vocab_meta.get(&item.entity_id) {
                let (t, a) = lookup_book_title_author(bid, preview, &lookup.books);
                (Some(t), a, Some(word.clone()))
            } else {
                (None, None, None)
            }
        }
        SyncDomain::Collections => {
            let name = preview
                .projected_preview
                .collections
                .get(&item.entity_id)
                .and_then(|c| c.name.clone())
                .or_else(|| lookup.collection_name.get(&item.entity_id).cloned());
            (None, None, name)
        }
        SyncDomain::Chats => {
            if let Some(c) = preview.projected_preview.chats.get(&item.entity_id) {
                let (t, a) = lookup_book_title_author(&c.book_id, preview, &lookup.books);
                (Some(t), a, c.title.clone())
            } else if let Some((bid, title)) = lookup.chat_meta.get(&item.entity_id) {
                let (t, a) = lookup_book_title_author(bid, preview, &lookup.books);
                (Some(t), a, Some(title.clone()))
            } else {
                (None, None, None)
            }
        }
        SyncDomain::ChatMessages => {
            let chat_id = preview
                .projected_preview
                .chat_messages
                .get(&item.entity_id)
                .map(|m| m.chat_id.as_str())
                .or_else(|| lookup.chat_msg_chat.get(&item.entity_id).map(String::as_str));
            if let Some(cid) = chat_id {
                if let Some(c) = preview.projected_preview.chats.get(cid) {
                    let (t, a) = lookup_book_title_author(&c.book_id, preview, &lookup.books);
                    return (Some(t), a, c.title.clone());
                } else if let Some((bid, title)) = lookup.chat_meta.get(cid) {
                    let (t, a) = lookup_book_title_author(bid, preview, &lookup.books);
                    return (Some(t), a, Some(title.clone()));
                }
            }
            (None, None, None)
        }
        SyncDomain::CollectionMemberships => (None, None, None),
    }
}

fn format_conflict_item(
    item: &ConflictItem,
    preview: &RecoveryPreview,
    lookup: &LocalEntityLookup,
) -> PreviewConflictItem {
    let (book_title, book_author, item_label) = resolve_conflict_context(item, preview, lookup);

    let (local_status, remote_status, local_progress, remote_progress) =
        if item.domain == SyncDomain::ReadingStates {
            (
                extract_reading_status(&item.local_summary),
                extract_reading_status(&item.remote_or_baseline_summary),
                extract_progress_percent(&item.local_summary),
                extract_progress_percent(&item.remote_or_baseline_summary),
            )
        } else {
            (None, None, None, None)
        };

    let (local_summary, local_value_kind) = format_conflict_value_field(&item.local_summary, item, true);
    let (remote_summary, remote_value_kind) =
        format_conflict_value_field(&item.remote_or_baseline_summary, item, false);

    let kind = match item.kind {
        ConflictKind::AmbiguousFieldDifference => "ambiguous_field_difference",
        ConflictKind::ConcurrentLocalAndRemoteEdit => "concurrent_local_and_remote_edit",
        ConflictKind::DeletedInBaselineWithLocalEdit => "deleted_in_baseline_with_local_edit",
        ConflictKind::AnchorMismatch => "anchor_mismatch",
        ConflictKind::ReadingPositionConflict => "reading_position_conflict",
        ConflictKind::HighlightNoteConflict => "highlight_note_conflict",
        ConflictKind::DeletionSurvival => "deletion_survival",
    };

    let domain = match item.domain {
        SyncDomain::Books => "books",
        SyncDomain::ReadingStates => "reading_state",
        SyncDomain::Highlights => "highlights",
        SyncDomain::Bookmarks => "bookmarks",
        SyncDomain::VocabWords => "vocab",
        SyncDomain::Collections => "collections",
        SyncDomain::CollectionMemberships => "collection_memberships",
        SyncDomain::Chats => "chats",
        SyncDomain::ChatMessages => "chat_messages",
    };

    let allowed_choices = item
        .allowed_choices
        .iter()
        .map(|c| match c {
            ConflictDecisionChoice::KeepRemoteOrBaseline => "keep_remote_or_baseline".to_string(),
            ConflictDecisionChoice::KeepLocalAsNewEdit => "keep_local_as_new_edit".to_string(),
            ConflictDecisionChoice::KeepBothAsConflict => "keep_both_as_conflict".to_string(),
        })
        .collect();

    PreviewConflictItem {
        conflict_id: item.conflict_id.clone(),
        kind: kind.to_string(),
        domain: domain.to_string(),
        entity_id: item.entity_id.clone(),
        book_title,
        book_author,
        item_label,
        field: item.field.clone(),
        local_summary,
        remote_summary,
        local_value_kind: Some(local_value_kind.to_string()),
        remote_value_kind: Some(remote_value_kind.to_string()),
        local_status,
        remote_status,
        local_progress,
        remote_progress,
        requires_decision: item.requires_decision,
        allowed_choices,
    }
}

fn format_blocker_item(
    blocker: &RecoveryBlocker,
    preview: &RecoveryPreview,
    lookup: &LocalEntityLookup,
    formatted_conflicts: &[PreviewConflictItem],
) -> PreviewBlockerItem {
    let local_meta = &lookup.books;
    match blocker {
        RecoveryBlocker::DestinationNotEmpty { .. } => PreviewBlockerItem {
            code: "destination_not_empty".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::RemoteLibraryMissing { .. } => PreviewBlockerItem {
            code: "remote_library_missing".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::AnotherDestinationActive { .. } => PreviewBlockerItem {
            code: "another_destination_active".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: false,
        },
        RecoveryBlocker::AccountMismatch { observed, .. } => PreviewBlockerItem {
            code: if observed.is_none() {
                "account_signed_out".to_string()
            } else {
                "account_mismatch".to_string()
            },
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::IncompleteRemoteMigration { .. } => PreviewBlockerItem {
            code: "incomplete_remote_migration".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::MissingOrDelayedBaseline { .. } => PreviewBlockerItem {
            code: "missing_or_delayed_baseline".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::MultipleIncompatibleBaselines {
            candidate_baseline_ids,
            ..
        } => PreviewBlockerItem {
            code: "multiple_incompatible_baselines".to_string(),
            affected_items: Vec::new(),
            candidate_ids: candidate_baseline_ids.clone(),
            retryable: true,
        },
        RecoveryBlocker::UnverifiableRemoteBaseline { .. }
        | RecoveryBlocker::IncompatibleRemoteBaseline { .. } => PreviewBlockerItem {
            code: "unverifiable_remote_baseline".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::UnsupportedRemoteFormat { .. } => PreviewBlockerItem {
            code: "remote_format_unsupported".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: false,
        },
        RecoveryBlocker::UnresolvedLegacyMetadata { .. } => PreviewBlockerItem {
            code: "unresolved_legacy_metadata".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::UnresolvedBookOriginals { book_ids } => PreviewBlockerItem {
            code: "unresolved_book_originals".to_string(),
            affected_items: book_ids
                .iter()
                .map(|id| lookup_book_title_author(id, preview, local_meta).0)
                .collect(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::IncompatibleInputs { .. } => PreviewBlockerItem {
            code: "incompatible_inputs".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: false,
        },
        RecoveryBlocker::AnchorConflicts { book_ids } => {
            // `planner.rs` collects entity_ids across books, highlights,
            // bookmarks, vocab, and chats into `book_ids`. Resolve ONLY real
            // known book IDs (never falling back to raw highlight/bookmark IDs!)
            // plus deduplicated human-readable conflict labels!
            let mut items: Vec<String> = Vec::new();
            for id in book_ids {
                if let Some(bp) = preview.projected_preview.books.get(id) {
                    if let Some(title) = bp.title.as_deref().filter(|s| !s.trim().is_empty()) {
                        let s = title.to_string();
                        if !items.contains(&s) {
                            items.push(s);
                        }
                        continue;
                    }
                }
                if let Some((title, _)) = local_meta.get(id) {
                    if !title.trim().is_empty() && !items.contains(title) {
                        items.push(title.clone());
                    }
                }
            }
            for c in formatted_conflicts
                .iter()
                .filter(|c| c.kind == "anchor_mismatch")
            {
                let label = match (&c.book_title, &c.item_label) {
                    (Some(b), Some(l)) if !l.trim().is_empty() => format!("{b} — {l}"),
                    (Some(b), _) => b.clone(),
                    (None, Some(l)) if !l.trim().is_empty() => l.clone(),
                    _ => continue,
                };
                if !items.contains(&label) {
                    items.push(label);
                }
            }
            PreviewBlockerItem {
                code: "anchor_conflicts".to_string(),
                affected_items: items,
                candidate_ids: Vec::new(),
                retryable: false,
            }
        }
        RecoveryBlocker::UnresolvedOwnership { .. } => PreviewBlockerItem {
            code: "unresolved_ownership".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: false,
        },
        RecoveryBlocker::MissingRequiredSource { .. } => PreviewBlockerItem {
            code: "missing_required_source".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::SourceAliasesActiveLibrary => PreviewBlockerItem {
            code: "invalid_active_path".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: false,
        },
        RecoveryBlocker::IncompleteRemoteState { .. } => PreviewBlockerItem {
            code: "incomplete_discovery".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::UnverifiableLegacyOperation {
            entity_kind,
            entity_id,
            ..
        } => {
            let affected_items = if entity_kind == "book" {
                vec![lookup_book_title_author(entity_id, preview, local_meta).0]
            } else if entity_kind == "collection_book" {
                if let Some((_, bid)) = entity_id.split_once(':') {
                    vec![lookup_book_title_author(bid, preview, local_meta).0]
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            PreviewBlockerItem {
                code: "unverifiable_edits".to_string(),
                affected_items,
                candidate_ids: Vec::new(),
                retryable: false,
            }
        }
        RecoveryBlocker::SiblingLibrariesDetected { .. } => PreviewBlockerItem {
            code: "ambiguous_sibling_libraries".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
        RecoveryBlocker::PausedDestinationBlocksBinding { reason, .. } => {
            let code = if reason.as_deref() == Some("other_destination_has_unresolved_stage") {
                "other_destination_has_unresolved_stage"
            } else {
                "account_switch_confirmation_required"
            };
            PreviewBlockerItem {
                code: code.to_string(),
                affected_items: Vec::new(),
                candidate_ids: Vec::new(),
                retryable: false,
            }
        }
        RecoveryBlocker::CrossDestinationHistoryConflict { .. } => PreviewBlockerItem {
            code: "cross_destination_history_blocked".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: false,
        },
        RecoveryBlocker::EmptyLocalLibrary => PreviewBlockerItem {
            code: "empty_local_library".to_string(),
            affected_items: Vec::new(),
            candidate_ids: Vec::new(),
            retryable: true,
        },
    }
}

fn compute_legacy_listing_fingerprint(
    inspector: &ReadOnlyIcloudInspector<SyncBackend>,
) -> AppResult<Sha256Digest> {
    use sha2::{Digest, Sha256};

    let docs_root = inspector.documents_root();
    let listing = inspector
        .backend()
        .list_tree(inspector.container_root(), &docs_root)
        .map_err(|e| sync_err(map_icloud_err_code(&e)))?;
    if !listing.listing_complete {
        return Err(sync_err("incomplete_discovery"));
    }

    let mut legacy_entries = Vec::new();
    for entry in &listing.entries {
        let Some(doc_rel) = entry
            .relative_path
            .strip_prefix("Documents/")
            .or_else(|| entry.relative_path.strip_prefix("documents/"))
        else {
            continue;
        };
        if doc_rel.is_empty() || doc_rel == "v2" || doc_rel.starts_with("v2/") {
            continue;
        }
        let top = doc_rel.split('/').next().unwrap_or("");
        let top_logical = crate::sync::icloud::strip_icloud_placeholder_name(top);
        let is_legacy = matches!(
            top_logical,
            "books"
                | "covers"
                | "logs"
                | "devices"
                | "quill.db"
                | "quill.db-wal"
                | "quill.db-shm"
                | "quill.db-journal"
        );
        if is_legacy {
            legacy_entries.push(entry);
        }
    }
    legacy_entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    let mut hasher = Sha256::new();
    hasher.update(b"quill-fresh-start-legacy-listing-v1:");
    for e in legacy_entries {
        hasher.update(e.relative_path.as_bytes());
        hasher.update(b"|");
        hasher.update([
            u8::from(e.is_directory),
            u8::from(e.is_symlink),
            u8::from(e.is_placeholder),
        ]);
        if !e.is_directory && !e.is_symlink {
            let abs = inspector.container_root().join(&e.relative_path);
            if let Ok(meta) = std::fs::symlink_metadata(&abs) {
                if !meta.file_type().is_symlink() {
                    let id = crate::sync::icloud::file_identity_from_metadata(&meta);
                    hasher.update(id.dev.to_be_bytes());
                    hasher.update(id.ino.to_be_bytes());
                    hasher.update(id.byte_length.to_be_bytes());
                    hasher.update(id.mtime_sec.to_be_bytes());
                    hasher.update(id.mtime_nsec.to_be_bytes());
                }
            }
        }
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Sha256Digest::parse_canonical(&format!("sha256:{hex}"))
        .map_err(|_| sync_err("internal_error"))
}

fn parse_and_validate_decisions(
    raw: &HashMap<String, String>,
    allowed: &BTreeMap<String, Vec<ConflictDecisionChoice>>,
) -> AppResult<BTreeMap<String, ConflictDecisionChoice>> {
    let mut parsed = BTreeMap::new();
    for (conflict_id, choice_str) in raw {
        let Some(allowed_for_id) = allowed.get(conflict_id) else {
            return Err(sync_err("invalid_decision"));
        };
        let choice = match choice_str.as_str() {
            "keep_remote_or_baseline" => ConflictDecisionChoice::KeepRemoteOrBaseline,
            "keep_local_as_new_edit" => ConflictDecisionChoice::KeepLocalAsNewEdit,
            "keep_both_as_conflict" => ConflictDecisionChoice::KeepBothAsConflict,
            _ => return Err(sync_err("invalid_decision")),
        };
        if !allowed_for_id.contains(&choice) {
            return Err(sync_err("invalid_decision"));
        }
        parsed.insert(conflict_id.clone(), choice);
    }
    for required_id in allowed.keys() {
        if !parsed.contains_key(required_id) {
            return Err(sync_err("missing_decision"));
        }
    }
    Ok(parsed)
}
