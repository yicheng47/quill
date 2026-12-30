//! macOS iCloud Drive adapter behind `SyncObjectProvider` (#370 M4b).
//!
//! Architecture & safety invariants:
//! - Reuses `sync/icloud_probe.rs` guards and constants (`ICLOUD_CONTAINER_ID`,
//!   `EXPECTED_MAC_BUNDLE_ID`, `DEFAULT_PROBE_TIMEOUT`, off-main-thread check).
//! - Production container resolution requires explicit user consent, explicit
//!   pre-upload disclosure acknowledgement (`PROVIDER_MANAGED_DISCLOSURE_ID`),
//!   non-dev (`!is_dev`), macOS (`cfg!(target_os = "macos")`), and the signed
//!   `com.wycstudios.quill` bundle. Never guesses paths from `HOME`, never
//!   touches development data, and never runs unrequested Apple queries on
//!   startup.
//! - Scopes all reads and writes strictly beneath
//!   `<container>/Documents/v2/libraries/<library-id>/` (with portable
//!   `ObjectKey` strings `v2/libraries/<library-id>/...` relative to
//!   `Documents/`), keeping v2 completely separate from legacy files directly
//!   under `Documents/` and rejecting symlinks, path aliasing, conflict copies,
//!   and cross-library access.
//! - Uses short coordinated reads/writes off the UI thread with 64 KiB
//!   streamed file handling, immutable create with content verification, and
//!   local non-ubiquitous temp staging so temporary files never enter iCloud.
//! - Observes iCloud upload and download state asynchronously OUTSIDE file
//!   coordination. Never infers upload confirmation from local file presence.
//! - Treats unavailable, delayed, evicted, and `.icloud` placeholder objects
//!   as unresolved, requesting downloads with bounded concurrency, exponential
//!   backoff, low-space protection, and explicit cancellation so a delayed
//!   cover never blocks other reading.
//! - Binds opaque account identity via native object equality (`isEqual:` on
//!   macOS), stores archived tokens exclusively in local `secrets.db`, pauses
//!   on sign-out or mismatch, requires explicit confirmation to change account,
//!   and discovers sibling libraries on every reconciliation pass without ever
//!   auto-joining or claiming sync completion across siblings.

#[cfg(target_os = "macos")]
pub mod native_macos;
pub mod legacy_reset;
pub mod read_only;
pub mod simulated_backend;
#[cfg(test)]
mod tests;

pub use legacy_reset::{
    execute_scoped_legacy_reset, scan_legacy_reset_inventory, validate_legacy_reset_dir_rel_path,
    validate_legacy_reset_file_rel_path, LegacyResetBindingGuard, LegacyResetError,
    LegacyResetExecutionOutcome, LegacyResetFileCategory, LegacyResetFileEntry,
    LegacyResetInventory, RequiredV2Presence,
};
pub use read_only::{
    ContainerDiscovery, IcloudLegacySource, ReadOnlyIcloudInspector, ReadOnlyIcloudProvider,
};

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use rusqlite::{params, TransactionBehavior};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::db::Db;
use crate::secrets::Secrets;
use crate::sync::format::{
    check_blob_payload_allowed, LibraryId, ObjectKey, ProtectionMode, Sha256Digest,
    MAX_METADATA_OBJECT_BYTES, PROTECTION_MODE_PROVIDER_MANAGED,
    PROTECTION_MODE_UNENCRYPTED_TEST_DRAFT, PROVIDER_MANAGED_DISCLOSURE_ID,
};
use crate::sync::icloud_probe::{
    is_off_main_thread, DEFAULT_PROBE_TIMEOUT, EXPECTED_MAC_BUNDLE_ID, ICLOUD_CONTAINER_ID,
};
use crate::sync::publish::{
    bind_destination, handle_account_change, load_destination, pause_binding_for_account_change,
    resume_destination_if_account_matches, verify_blob_file_streaming, BindingToken,
    ConfirmationStatus, DestinationKey, DestinationStatus, DurablePublishError, ObjectMeta,
    ObjectSummary, ProviderError, ProviderMetrics, ProviderResult, PublicationRuntimeMode,
    PutOutcome, SyncObjectProvider,
};

pub const ICLOUD_PROVIDER_NAME: &str = "icloud";
/// Canonical library ID for all brand-new iCloud v2 setups (including first
/// legacy conversion when no v2 library exists yet). Existing non-default IDs
/// (e.g., `lib-...` created by older builds) remain valid on the wire and are
/// reused in place when discovered alone.
pub const DEFAULT_ICLOUD_LIBRARY_ID: &str = "default";

pub fn default_icloud_library_id() -> LibraryId {
    LibraryId::parse(DEFAULT_ICLOUD_LIBRARY_ID).expect("static canonical default library id")
}
pub const ICLOUD_DOCUMENTS_SUBDIR: &str = "Documents";
pub const V2_LIBRARIES_REL_DIR: &str = "Documents/v2/libraries";
pub const DEFAULT_MAX_CONCURRENT_DOWNLOADS: usize = 4;
pub const DEFAULT_MIN_FREE_SPACE_BYTES: u64 = 32 * 1024 * 1024;
pub const DEFAULT_DOWNLOAD_INITIAL_BACKOFF_MS: i64 = 2_000;
pub const DEFAULT_DOWNLOAD_MAX_BACKOFF_MS: i64 = 300_000;

const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const SECRET_ACCOUNT_TOKEN_PREFIX: &str = "sync:icloud:account_token:";
const REDACTED_UNMATCHED_ACCOUNT_SENTINEL: &str = "icloud-unmatched-account";

// -----------------------------------------------------------------------------
// Consent, Activation Gate & Redacted Errors
// -----------------------------------------------------------------------------

/// Explicit user consent capability required before resolving or transferring
/// through iCloud Drive. Cannot be synthesized from `Default`, environment
/// variables, URLs, or renderer IPC in M4b.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcloudConsent {
    read_only_only: bool,
    acknowledged_disclosure_id: Option<String>,
}

impl IcloudConsent {
    /// Explicit consent for read-only container inspection / preview only.
    /// Cannot authorize cloud writes or enabling sync.
    pub fn read_only_discovery() -> Self {
        Self {
            read_only_only: true,
            acknowledged_disclosure_id: None,
        }
    }

    /// Explicit consent authorizing `provider_managed` sync after presenting
    /// the mandatory pre-upload disclosure (`PROVIDER_MANAGED_DISCLOSURE_ID`)
    /// stating that Quill itself does not encrypt books, covers, notes, or chats.
    pub fn for_provider_managed_sync(acknowledged_disclosure_id: &str) -> Result<Self, IcloudError> {
        if acknowledged_disclosure_id != PROVIDER_MANAGED_DISCLOSURE_ID {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        Ok(Self {
            read_only_only: false,
            acknowledged_disclosure_id: Some(acknowledged_disclosure_id.to_string()),
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only_only
    }

    pub fn has_provider_managed_disclosure(&self) -> bool {
        !self.read_only_only
            && self.acknowledged_disclosure_id.as_deref() == Some(PROVIDER_MANAGED_DISCLOSURE_ID)
    }
}

/// Explicit user confirmation token required to switch an active or paused
/// iCloud binding to a DIFFERENT Apple account. Pins the previous account, the
/// intended new opaque account token, and the intended library ID so a
/// confirmation for A->B on library L1 can NEVER be reused for account C or
/// library L2.
#[derive(Clone)]
pub struct AccountSwitchConfirmation {
    pub previous_account_id: String,
    pub intended_new_token: Arc<dyn OpaqueAccountToken>,
    pub intended_library_id: LibraryId,
    pub acknowledged_disclosure_id: String,
}

impl fmt::Debug for AccountSwitchConfirmation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountSwitchConfirmation")
            .field("previous_account_id", &self.previous_account_id)
            .field("intended_new_token", &"<redacted>")
            .field("intended_library_id", &self.intended_library_id)
            .field(
                "acknowledged_disclosure_id",
                &self.acknowledged_disclosure_id,
            )
            .finish()
    }
}

impl AccountSwitchConfirmation {
    pub fn new(
        previous_account_id: impl Into<String>,
        intended_new_token: Arc<dyn OpaqueAccountToken>,
        intended_library_id: LibraryId,
        acknowledged_disclosure_id: &str,
    ) -> Result<Self, IcloudError> {
        if acknowledged_disclosure_id != PROVIDER_MANAGED_DISCLOSURE_ID {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        Ok(Self {
            previous_account_id: previous_account_id.into(),
            intended_new_token,
            intended_library_id,
            acknowledged_disclosure_id: acknowledged_disclosure_id.to_string(),
        })
    }
}

/// Sanitized, bounded error categories for the macOS iCloud adapter.
/// Never carries raw filesystem paths, container roots, Apple IDs, or private
/// identity tokens.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum IcloudError {
    #[error("icloud production container access refused in development build")]
    RefusedInDev,
    #[error("icloud production container access refused outside {EXPECTED_MAC_BUNDLE_ID} bundle")]
    RefusedUnbundled,
    #[error("icloud sync is unsupported on this platform")]
    UnsupportedPlatform,
    #[error("explicit user consent is required before accessing icloud")]
    ConsentRequired,
    #[error("pre-upload provider-managed storage disclosure must be acknowledged before enabling sync")]
    DisclosureNotAcknowledged,
    #[error("icloud native operations must run off the UI/main thread")]
    MainThreadForbidden,
    #[error("icloud ubiquity container is currently unavailable")]
    ContainerUnavailable,
    #[error("icloud ubiquity container lookup timed out")]
    ContainerTimedOut,
    #[error("icloud account is signed out")]
    AccountSignedOut,
    #[error("icloud account identity does not match bound account")]
    AccountMismatch,
    #[error("explicit confirmation is required to switch to a different icloud account")]
    AccountSwitchConfirmationRequired,
    #[error("icloud storage quota exceeded")]
    QuotaExceeded,
    #[error("icloud storage is offline or unreachable")]
    Offline,
    #[error("insufficient local disk space for icloud transfer")]
    LowDiskSpace,
    #[error("symlink rejected in icloud container namespace")]
    SymlinkRejected,
    #[error("path aliasing or out-of-scope container path rejected")]
    PathAliasingRejected,
    #[error("icloud item has unresolved conflicts")]
    UnresolvedConflict,
    #[error("icloud item is an unresolved placeholder awaiting download")]
    PlaceholderPending,
    #[error("icloud file coordination failed: {code}")]
    CoordinatorFailed { code: String },
    #[error("icloud permission denied")]
    PermissionDenied,
    #[error("icloud transfer cancelled")]
    Cancelled,
    #[error("ambiguous_sibling_libraries: multiple v2 libraries detected in icloud container")]
    AmbiguousSiblingLibraries,
    #[error("remote_library_missing: bound v2 library directory is missing or replaced by a placeholder")]
    RemoteLibraryMissing,
    #[error("icloud account token persistence error: {code}")]
    TokenArchiveError { code: String },
    #[error("icloud container I/O failed: {code}")]
    Io { code: String },
    #[error("invalid icloud object key or prefix: {code}")]
    InvalidKey { code: String },
    #[error("durable sync state error: {code}")]
    DurableState { code: String },
}

impl IcloudError {
    pub const fn category_code(&self) -> &'static str {
        match self {
            Self::RefusedInDev => "refused_in_dev",
            Self::RefusedUnbundled => "refused_unbundled",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::ConsentRequired => "consent_required",
            Self::DisclosureNotAcknowledged => "disclosure_not_acknowledged",
            Self::MainThreadForbidden => "main_thread_forbidden",
            Self::ContainerUnavailable => "container_unavailable",
            Self::ContainerTimedOut => "container_timed_out",
            Self::AccountSignedOut => "account_signed_out",
            Self::AccountMismatch => "account_mismatch",
            Self::AccountSwitchConfirmationRequired => "account_switch_confirmation_required",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Offline => "offline",
            Self::LowDiskSpace => "low_disk_space",
            Self::SymlinkRejected => "symlink_rejected",
            Self::PathAliasingRejected => "path_aliasing_rejected",
            Self::UnresolvedConflict => "unresolved_conflict",
            Self::PlaceholderPending => "placeholder_pending",
            Self::CoordinatorFailed { .. } => "coordinator_failed",
            Self::PermissionDenied => "permission_denied",
            Self::Cancelled => "cancelled",
            Self::AmbiguousSiblingLibraries => "ambiguous_sibling_libraries",
            Self::RemoteLibraryMissing => "remote_library_missing",
            Self::TokenArchiveError { .. } => "token_archive_error",
            Self::Io { .. } => "io_error",
            Self::InvalidKey { .. } => "invalid_key",
            Self::DurableState { .. } => "durable_state",
        }
    }
}

/// Sanitize any free-form OS error detail so container paths, `/Users/...`,
/// `Mobile Documents`, email addresses, or long raw tokens can never leak into
/// logs, SQLite `last_error`, or IPC payloads.
pub fn sanitize_detail(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if raw.contains('/')
        || raw.contains('\\')
        || raw.contains('@')
        || lower.contains("mobile documents")
        || lower.contains("users")
        || lower.contains("application support")
        || raw.len() > 96
    {
        return "redacted_system_error".to_string();
    }
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.' | ' ' | '(' | ')'))
        .collect()
}

pub fn sanitize_io_error(err: &std::io::Error) -> IcloudError {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::PermissionDenied => IcloudError::PermissionDenied,
        ErrorKind::Interrupted => IcloudError::Cancelled,
        _ => {
            #[cfg(unix)]
            if let Some(code) = err.raw_os_error() {
                if code == libc::ENOSPC {
                    return IcloudError::LowDiskSpace;
                }
                if code == libc::EDQUOT {
                    return IcloudError::QuotaExceeded;
                }
                return IcloudError::Io {
                    code: format!("os_errno_{code}"),
                };
            }
            IcloudError::Io {
                code: format!("{:?}", err.kind()),
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Opaque Account Identity & Backend Trait
// -----------------------------------------------------------------------------

/// Opaque handle representing an iCloud account identity token.
///
/// Equality MUST use native object equality (`[lhs isEqual:rhs]` on macOS),
/// NEVER comparing archived bytes across launches.
pub trait OpaqueAccountToken: Send + Sync + fmt::Debug {
    /// Native object equality (`isEqual:` on macOS).
    fn token_equals(&self, other: &dyn OpaqueAccountToken) -> bool;

    /// Serialize token for local-only storage inside `secrets.db`.
    /// Never written to logs, IPC, `quill.db`, or synced objects.
    fn archive_bytes(&self) -> Result<Vec<u8>, IcloudError>;

    /// Downcast hook for native object comparison.
    fn as_any(&self) -> &dyn Any;
}

/// File identity captured from `fstat` / `lstat` to ensure pre-read metadata,
/// coordinated file reads, and post-read upload/download status refer to the
/// exact same file version (never swapped mid-verification).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub byte_length: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
}

pub(crate) fn file_identity_from_metadata(meta: &fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            byte_length: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec().try_into().unwrap_or(0),
        }
    }
    #[cfg(not(unix))]
    {
        let (mtime_sec, mtime_nsec) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
            .unwrap_or((0, 0));
        FileIdentity {
            dev: 0,
            ino: 0,
            byte_length: meta.len(),
            mtime_sec,
            mtime_nsec,
        }
    }
}

/// Sealed capability representing a container root resolved strictly through
/// `IcloudSystemBackend::resolve_container_root` under explicit consent.
/// Prevents bypassing consent or passing arbitrary native container paths to
/// `IcloudProvider::new`. Custom `Debug` redacts the private container path.
#[derive(Clone)]
pub struct ResolvedIcloudContainer {
    root: PathBuf,
    consent: IcloudConsent,
    is_native: bool,
}

impl fmt::Debug for ResolvedIcloudContainer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedIcloudContainer")
            .field("root", &"<redacted>")
            .field("consent", &self.consent)
            .field("is_native", &self.is_native)
            .finish()
    }
}

impl ResolvedIcloudContainer {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn consent(&self) -> &IcloudConsent {
        &self.consent
    }

    pub fn is_native(&self) -> bool {
        self.is_native
    }
}

/// Resolve the iCloud ubiquity container through `backend` under explicit
/// consent and non-dev/platform/signing guards, returning a sealed capability
/// required to construct `IcloudProvider`.
pub fn resolve_icloud_container<B: IcloudSystemBackend>(
    backend: &B,
    is_dev: bool,
    consent: &IcloudConsent,
    timeout: Duration,
) -> Result<ResolvedIcloudContainer, IcloudError> {
    let root = backend.resolve_container_root(is_dev, consent, timeout)?;
    Ok(ResolvedIcloudContainer {
        root,
        consent: consent.clone(),
        is_native: backend.is_native_production_backend(),
    })
}

/// Download availability reported asynchronously by iCloud Drive metadata.
///
/// Per Apple's `URLUbiquitousItemDownloadingStatus`, ONLY `Current` guarantees
/// the local copy matches the most recent version in iCloud; `Downloaded`
/// indicates a potentially stale local copy whose remote version is newer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAvailability {
    /// Materialized locally and matches current remote version (`Current`).
    Current,
    /// Stale local copy exists while a newer remote version is available (`Downloaded`).
    Downloaded,
    /// Placeholder (`.name.icloud`), dataless (`SF_DATALESS`), or evicted (`NotDownloaded`).
    NotDownloaded,
}

/// Bounded transfer error classification mapped from macOS `NSError` or test
/// fault injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcloudTransferErrorKind {
    QuotaExceeded,
    Offline,
    LowDiskSpace,
    PermissionDenied,
    CoordinatorFailed,
    Cancelled,
    Transient,
}

impl IcloudTransferErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExceeded => "quota_exceeded",
            Self::Offline => "offline",
            Self::LowDiskSpace => "low_disk_space",
            Self::PermissionDenied => "permission_denied",
            Self::CoordinatorFailed => "coordinator_failed",
            Self::Cancelled => "cancelled",
            Self::Transient => "transient",
        }
    }
}

/// Asynchronous ubiquitous item metadata observed OUTSIDE file coordination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UbiquitousItemState {
    pub exists: bool,
    pub is_regular_file: bool,
    pub is_directory: bool,
    pub is_symlink: bool,
    /// Apple `NSURLUbiquitousItemIsUploadedKey`.
    pub is_uploaded: bool,
    /// Apple `NSURLUbiquitousItemIsUploadingKey`.
    pub is_uploading: bool,
    /// Apple `NSURLUbiquitousItemUploadingErrorKey` (sanitized).
    pub uploading_error: Option<(IcloudTransferErrorKind, String)>,
    /// Apple `NSURLUbiquitousItemDownloadingStatusKey` (+ dataless/placeholder check).
    pub download_status: DownloadAvailability,
    /// Apple `NSURLUbiquitousItemIsDownloadingKey`.
    pub is_downloading: bool,
    /// Apple `NSURLUbiquitousItemDownloadingErrorKey` (sanitized).
    pub downloading_error: Option<(IcloudTransferErrorKind, String)>,
    /// Apple `NSURLUbiquitousItemHasUnresolvedConflictsKey`.
    pub has_unresolved_conflicts: bool,
    /// Reported byte length when materialized.
    pub file_size: Option<u64>,
    /// OS file identity (`dev`/`ino`/`len`/`mtime`) when materialized locally.
    pub file_identity: Option<FileIdentity>,
}

impl UbiquitousItemState {
    pub fn missing() -> Self {
        Self {
            exists: false,
            is_regular_file: false,
            is_directory: false,
            is_symlink: false,
            is_uploaded: false,
            is_uploading: false,
            uploading_error: None,
            download_status: DownloadAvailability::NotDownloaded,
            is_downloading: false,
            downloading_error: None,
            has_unresolved_conflicts: false,
            file_size: None,
            file_identity: None,
        }
    }
}

/// One entry returned by `IcloudSystemBackend::list_tree`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedContainerEntry {
    /// Forward-slash relative path from container root (e.g. `Documents/v2/libraries/...`).
    pub relative_path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    /// True if the file on disk is a `.name.icloud` placeholder or dataless.
    pub is_placeholder: bool,
}

/// Container directory listing with explicit completeness and pruning proof flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingResult {
    pub entries: Vec<ListedContainerEntry>,
    /// True ONLY when container enumeration finished with zero I/O errors,
    /// zero omitted entries, and zero ungathered metadata errors.
    pub listing_complete: bool,
    /// True ONLY when the backend can affirmatively prove the listing is
    /// server-authoritative for destructive pruning (no unseen remote clone
    /// generation can exist). Strictly `false` on real macOS iCloud Drive.
    pub authoritative_for_pruning: bool,
}

/// Handle keeping macOS run-loop observers (account change + remote updates)
/// alive until explicitly stopped or dropped.
pub trait IcloudObserverHandle: Send + Sync {
    fn stop(&self);

    /// Stop and wait up to `timeout` for observer threads to exit cleanly.
    /// Returns `true` if teardown finished within `timeout`, `false` if timed out.
    fn stop_bounded(&self, _timeout: Duration) -> bool {
        self.stop();
        true
    }

    /// Optional exit signal for any background run-loop thread owned by the
    /// observer handle, allowing callers to track completion after a timed-out
    /// `stop_bounded`.
    fn exited_signal(&self) -> Option<Arc<(Mutex<bool>, std::sync::Condvar)>> {
        None
    }
}

/// System boundary implemented by `MacOsIcloudBackend` (real Foundation APIs)
/// on macOS and `InjectedIcloudBackend` in local tests.
pub trait IcloudSystemBackend: Send + Sync + 'static {
    /// Returns `true` ONLY for the real macOS Foundation production backend.
    fn is_native_production_backend(&self) -> bool {
        false
    }
    /// Resolve the existing ubiquity container root off the UI thread.
    /// Never guesses paths from `HOME` and enforces dev/platform/bundle/consent
    /// guards before touching Apple APIs.
    fn resolve_container_root(
        &self,
        is_dev: bool,
        consent: &IcloudConsent,
        timeout: Duration,
    ) -> Result<PathBuf, IcloudError>;

    /// Query the current opaque iCloud account identity token (`None` if signed out).
    fn current_account_token(&self) -> Result<Option<Arc<dyn OpaqueAccountToken>>, IcloudError>;

    /// Reconstruct a persisted opaque token from bytes stored in `secrets.db`.
    fn unarchive_account_token(
        &self,
        archived_bytes: &[u8],
    ) -> Result<Arc<dyn OpaqueAccountToken>, IcloudError>;

    /// Inspect ubiquitous item upload/download/conflict state OUTSIDE file coordination.
    fn item_state(&self, path: &Path) -> Result<UbiquitousItemState, IcloudError>;

    /// Trigger asynchronous iCloud download of an evicted/placeholder item
    /// (`NSFileManager::startDownloadingUbiquitousItemAtURL`) OUTSIDE file coordination.
    fn start_downloading(&self, path: &Path) -> Result<(), IcloudError>;

    /// Run a short coordinated read off the UI thread via `NSFileCoordinator`.
    fn coordinate_read(
        &self,
        path: &Path,
        without_changes: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError>;

    /// Run a short coordinated write off the UI thread via `NSFileCoordinator`.
    fn coordinate_write(
        &self,
        path: &Path,
        for_deleting: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError>;

    /// Enumerate entries under `dir_path` (inside `container_root`) without
    /// following symlinks.
    fn list_tree(
        &self,
        container_root: &Path,
        dir_path: &Path,
    ) -> Result<ListingResult, IcloudError>;

    /// Query available disk bytes on the filesystem containing `path`.
    fn available_disk_bytes(&self, path: &Path) -> Result<Option<u64>, IcloudError>;

    /// Start active run-loop observation for account sign-out/switch and remote
    /// container updates. Dropping or stopping the handle tears down observers
    /// cleanly with bounded join.
    fn start_observers(
        &self,
        container_root: &Path,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError>;

    /// Ensure initial container metadata gathering has completed before
    /// read-only inspection lists `Documents/`. Bounded by `timeout` and
    /// cooperative `cancel`; never writes or creates directories.
    fn ensure_metadata_gathered(
        &self,
        _container_root: &Path,
        _cancel: &AtomicBool,
        _timeout: Duration,
    ) -> Result<(), IcloudError> {
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Local Opaque Account Binding Helpers (`secrets.db` + `sync_destinations`)
// -----------------------------------------------------------------------------

fn account_token_secret_key(opaque_account_id: &str) -> String {
    format!("{SECRET_ACCOUNT_TOKEN_PREFIX}{opaque_account_id}")
}

/// Store the archived opaque Apple token in local `secrets.db` (never synced,
/// never written to `quill.db`, logs, or IPC).
pub fn save_bound_account_token(
    secrets: &Secrets,
    opaque_account_id: &str,
    token: &dyn OpaqueAccountToken,
) -> Result<(), IcloudError> {
    let archived = token.archive_bytes()?;
    let encoded = BASE64_STANDARD.encode(&archived);
    secrets
        .set(&account_token_secret_key(opaque_account_id), &encoded)
        .map_err(|_| IcloudError::TokenArchiveError {
            code: "secrets_write_failed".to_string(),
        })
}

/// Load and unarchive the bound opaque Apple token from local `secrets.db`.
pub fn load_bound_account_token<B: IcloudSystemBackend>(
    secrets: &Secrets,
    backend: &B,
    opaque_account_id: &str,
) -> Result<Arc<dyn OpaqueAccountToken>, IcloudError> {
    let encoded = secrets
        .get(&account_token_secret_key(opaque_account_id))
        .ok_or_else(|| IcloudError::TokenArchiveError {
            code: "bound_token_missing".to_string(),
        })?;
    let archived = BASE64_STANDARD
        .decode(encoded.trim())
        .map_err(|_| IcloudError::TokenArchiveError {
            code: "bound_token_decode_failed".to_string(),
        })?;
    backend.unarchive_account_token(&archived)
}

/// Result of checking the live system account token against the bound token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountVerification {
    Matched,
    SignedOut,
    MismatchedAccount,
}

/// Check whether any existing `icloud` destination row in `sync_destinations`
/// blocks ordinary fresh binding (active destination, paused account mismatch
/// requiring explicit `confirm_icloud_account_switch`, or paused unsupported).
fn check_no_blocking_icloud_destination(db: &Db) -> Result<(), IcloudError> {
    let conn = db.reader();
    let mut stmt = conn
        .prepare(
            "SELECT status, is_active FROM sync_destinations WHERE provider = ?1",
        )
        .map_err(|_| IcloudError::DurableState {
            code: "query_icloud_destinations_failed".to_string(),
        })?;
    let rows: Vec<(String, i64)> = stmt
        .query_map(params![ICLOUD_PROVIDER_NAME], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .map_err(|_| IcloudError::DurableState {
            code: "query_icloud_destinations_failed".to_string(),
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| IcloudError::DurableState {
            code: "query_icloud_destinations_failed".to_string(),
        })?;

    for (status_raw, is_active) in rows {
        if is_active != 0 || status_raw == DestinationStatus::Active.as_str() {
            return Err(IcloudError::DurableState {
                code: "another_destination_active".to_string(),
            });
        }
        if status_raw == DestinationStatus::PausedAccountMismatch.as_str() {
            // Even when zero staged objects remain, switching away from a
            // paused account mismatch MUST go through explicit
            // `confirm_icloud_account_switch` (or resume same account).
            return Err(IcloudError::AccountSwitchConfirmationRequired);
        }
        if status_raw == DestinationStatus::PausedUnsupported.as_str() {
            return Err(IcloudError::DurableState {
                code: "destination_paused_paused_unsupported".to_string(),
            });
        }
    }
    Ok(())
}

/// Bind a local SQLite library to the current iCloud account using a random
/// opaque local binding ID (never the raw token or personal identifier),
/// storing the archived native token exclusively in `secrets.db`.
///
/// Refuses to bypass `confirm_icloud_account_switch` if an existing iCloud
/// destination is paused in `paused_account_mismatch` (even with zero pending
/// staged objects).
pub fn bind_icloud_destination<B: IcloudSystemBackend>(
    db: &Db,
    secrets: &Secrets,
    backend: &B,
    is_dev: bool,
    consent: &IcloudConsent,
    library_id: LibraryId,
) -> Result<(BindingToken, Arc<dyn OpaqueAccountToken>, ResolvedIcloudContainer), IcloudError> {
    if !consent.has_provider_managed_disclosure() {
        return Err(IcloudError::DisclosureNotAcknowledged);
    }
    check_no_blocking_icloud_destination(db)?;
    let resolved = resolve_icloud_container(backend, is_dev, consent, DEFAULT_PROBE_TIMEOUT)?;
    let Some(live_token) = backend.current_account_token()? else {
        return Err(IcloudError::AccountSignedOut);
    };

    let opaque_account_id = format!("icloud-acct-{}", Uuid::new_v4());
    save_bound_account_token(secrets, &opaque_account_id, live_token.as_ref())?;

    let dest = DestinationKey::new(ICLOUD_PROVIDER_NAME, opaque_account_id, library_id).map_err(
        |_| IcloudError::DurableState {
            code: "invalid_destination_key".to_string(),
        },
    )?;
    let binding_token = bind_destination(
        db,
        dest,
        ProtectionMode::ProviderManaged,
        PublicationRuntimeMode::Production,
    )
    .map_err(map_durable_err)?;

    Ok((binding_token, live_token, resolved))
}

/// Verify the live native account token against the archived token in
/// `secrets.db` WITHOUT mutating SQLite or holding any DB lock across the
/// native call.
pub fn check_bound_account_live<B: IcloudSystemBackend>(
    secrets: &Secrets,
    backend: &B,
    destination: &DestinationKey,
) -> Result<AccountVerification, IcloudError> {
    if destination.provider != ICLOUD_PROVIDER_NAME {
        return Err(IcloudError::InvalidKey {
            code: "non_icloud_destination".to_string(),
        });
    }
    let bound_token = load_bound_account_token(secrets, backend, &destination.account_id)?;
    let live_token = backend.current_account_token()?;
    match live_token {
        Some(live) if live.token_equals(bound_token.as_ref()) => Ok(AccountVerification::Matched),
        Some(_) => Ok(AccountVerification::MismatchedAccount),
        None => Ok(AccountVerification::SignedOut),
    }
}

/// Verify the live native account token and pause ONLY the exact active
/// `BindingToken` in SQLite on sign-out or mismatch (keeping native API calls
/// strictly off DB locks).
pub fn verify_or_pause_exact_binding<B: IcloudSystemBackend>(
    db: &Db,
    secrets: &Secrets,
    backend: &B,
    token: &BindingToken,
) -> Result<AccountVerification, IcloudError> {
    match check_bound_account_live(secrets, backend, &token.destination)? {
        AccountVerification::Matched => Ok(AccountVerification::Matched),
        AccountVerification::MismatchedAccount => {
            let _ = pause_binding_for_account_change(
                db,
                token,
                Some(REDACTED_UNMATCHED_ACCOUNT_SENTINEL),
            )
            .map_err(map_durable_err)?;
            Ok(AccountVerification::MismatchedAccount)
        }
        AccountVerification::SignedOut => {
            let _ = pause_binding_for_account_change(db, token, None).map_err(map_durable_err)?;
            Ok(AccountVerification::SignedOut)
        }
    }
}

/// Rebind or resume an existing persisted iCloud destination ONLY when the
/// live native account token equals (`isEqual:`) the token archived in
/// `secrets.db`. On sign-out or mismatch, pauses the destination immediately
/// and never redirects work to another account.
pub fn verify_or_pause_bound_account<B: IcloudSystemBackend>(
    db: &Db,
    secrets: &Secrets,
    backend: &B,
    destination: &DestinationKey,
) -> Result<AccountVerification, IcloudError> {
    match check_bound_account_live(secrets, backend, destination)? {
        AccountVerification::Matched => Ok(AccountVerification::Matched),
        AccountVerification::MismatchedAccount => {
            let _ = handle_account_change(
                db,
                ICLOUD_PROVIDER_NAME,
                Some(REDACTED_UNMATCHED_ACCOUNT_SENTINEL),
            )
            .map_err(map_durable_err)?;
            Ok(AccountVerification::MismatchedAccount)
        }
        AccountVerification::SignedOut => {
            let _ = handle_account_change(db, ICLOUD_PROVIDER_NAME, None)
                .map_err(map_durable_err)?;
            Ok(AccountVerification::SignedOut)
        }
    }
}

/// Resume a destination previously paused for `PausedAccountMismatch` ONLY
/// after verifying with native object equality (`isEqual:`) that the original
/// Apple account is signed in again.
pub fn resume_icloud_if_same_account<B: IcloudSystemBackend>(
    db: &Db,
    secrets: &Secrets,
    backend: &B,
    destination: &DestinationKey,
) -> Result<BindingToken, IcloudError> {
    let bound_token = load_bound_account_token(secrets, backend, &destination.account_id)?;
    let Some(live_token) = backend.current_account_token()? else {
        return Err(IcloudError::AccountSignedOut);
    };
    if !live_token.token_equals(bound_token.as_ref()) {
        return Err(IcloudError::AccountMismatch);
    }
    resume_destination_if_account_matches(
        db,
        destination,
        &destination.account_id,
        PublicationRuntimeMode::Production,
    )
    .map_err(map_durable_err)
}

/// Explicitly switch to a DIFFERENT Apple account after user confirmation.
/// Requires `AccountSwitchConfirmation` matching the paused previous account,
/// verifies the previous destination is paused/disconnected with no blocking
/// unresolved stage (enforced by M3b `bind_destination`), and binds a fresh
/// opaque account ID without ever redirecting the old account's queue.
#[allow(clippy::too_many_arguments)]
pub fn confirm_icloud_account_switch<B: IcloudSystemBackend>(
    db: &Db,
    secrets: &Secrets,
    backend: &B,
    is_dev: bool,
    consent: &IcloudConsent,
    confirmation: &AccountSwitchConfirmation,
    previous_destination: &DestinationKey,
    new_library_id: LibraryId,
) -> Result<(BindingToken, Arc<dyn OpaqueAccountToken>, ResolvedIcloudContainer), IcloudError> {
    if !consent.has_provider_managed_disclosure()
        || confirmation.acknowledged_disclosure_id != PROVIDER_MANAGED_DISCLOSURE_ID
    {
        return Err(IcloudError::DisclosureNotAcknowledged);
    }
    if confirmation.previous_account_id != previous_destination.account_id
        || confirmation.intended_library_id != new_library_id
    {
        return Err(IcloudError::AccountSwitchConfirmationRequired);
    }

    let prev_row = load_destination(db, previous_destination)
        .map_err(map_durable_err)?
        .ok_or(IcloudError::AccountSwitchConfirmationRequired)?;
    if prev_row.is_active
        || !matches!(
            prev_row.status,
            DestinationStatus::PausedAccountMismatch | DestinationStatus::Disconnected
        )
    {
        return Err(IcloudError::AccountSwitchConfirmationRequired);
    }

    let resolved = resolve_icloud_container(backend, is_dev, consent, DEFAULT_PROBE_TIMEOUT)?;
    let Some(live_token) = backend.current_account_token()? else {
        return Err(IcloudError::AccountSignedOut);
    };

    // Pin to the exact live Apple account token the user confirmed (native
    // `isEqual:`); fail closed if the account changed again (e.g., A->B->C).
    if !live_token.token_equals(confirmation.intended_new_token.as_ref()) {
        return Err(IcloudError::AccountSwitchConfirmationRequired);
    }

    if let Ok(prev_token) =
        load_bound_account_token(secrets, backend, &previous_destination.account_id)
    {
        if live_token.token_equals(prev_token.as_ref()) {
            // Same account signed back in — caller should resume instead of
            // switching to a new account binding.
            return Err(IcloudError::AccountSwitchConfirmationRequired);
        }
    }

    let new_opaque_account_id = format!("icloud-acct-{}", Uuid::new_v4());
    save_bound_account_token(secrets, &new_opaque_account_id, live_token.as_ref())?;

    let new_dest = DestinationKey::new(ICLOUD_PROVIDER_NAME, new_opaque_account_id, new_library_id)
        .map_err(|_| IcloudError::DurableState {
            code: "invalid_destination_key".to_string(),
        })?;
    let binding_token = bind_destination(
        db,
        new_dest,
        ProtectionMode::ProviderManaged,
        PublicationRuntimeMode::Production,
    )
    .map_err(map_durable_err)?;

    // Acknowledge the old paused row as disconnected ONLY after the new
    // binding succeeded (so any unresolved-stage failure leaves the pause
    // intact!).
    if prev_row.status == DestinationStatus::PausedAccountMismatch {
        let now = chrono::Utc::now().timestamp_millis();
        if let Ok(mut conn) = db.conn.lock() {
            if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
                let _ = tx.execute(
                    "UPDATE sync_destinations
                     SET status = 'disconnected', pause_reason = NULL, updated_at = ?1
                     WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4
                       AND status = 'paused_account_mismatch' AND is_active = 0",
                    params![
                        now,
                        previous_destination.provider,
                        previous_destination.account_id,
                        previous_destination.library_id.as_str(),
                    ],
                );
                let _ = tx.commit();
            }
        }
    }

    Ok((binding_token, live_token, resolved))
}

fn map_durable_err(err: DurablePublishError) -> IcloudError {
    match err {
        DurablePublishError::AccountMismatch { .. } => IcloudError::AccountMismatch,
        DurablePublishError::OtherDestinationHasUnresolvedStage { .. } => {
            IcloudError::DurableState {
                code: "other_destination_has_unresolved_stage".to_string(),
            }
        }
        DurablePublishError::AnotherDestinationActive { .. } => IcloudError::DurableState {
            code: "another_destination_active".to_string(),
        },
        DurablePublishError::DestinationPaused { status, .. } => IcloudError::DurableState {
            code: format!("destination_paused_{}", status.as_str()),
        },
        DurablePublishError::ProtectionModeMismatch { .. } => IcloudError::DurableState {
            code: "protection_mode_mismatch".to_string(),
        },
        DurablePublishError::StaleBinding { .. } | DurablePublishError::StaleCallback { .. } => {
            IcloudError::DurableState {
                code: "stale_binding".to_string(),
            }
        }
        other => IcloudError::DurableState {
            code: sanitize_detail(&other.to_string()),
        },
    }
}

// -----------------------------------------------------------------------------
// Bounded Download Request Scheduler (Concurrency + Backoff + Cancellation)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRetryState {
    pub attempt_count: u64,
    pub next_retry_at_ms: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSchedulerSnapshot {
    pub max_concurrent: usize,
    pub in_flight_count: usize,
    pub in_flight_keys: Vec<ObjectKey>,
    pub backed_off_keys: usize,
    pub total_requests_issued: u64,
    pub peak_concurrent: usize,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadScheduleDecision {
    Requested,
    AlreadyInFlight,
    DeferredConcurrencyLimit,
    DeferredBackoff,
    DeferredLowDiskSpace,
    Cancelled,
    Failed(IcloudTransferErrorKind),
}

const PLACEHOLDER_START_GRACE_MS: i64 = 3_000;

struct DownloadRequestScheduler {
    max_concurrent: usize,
    initial_backoff_ms: i64,
    max_backoff_ms: i64,
    in_flight: BTreeMap<ObjectKey, (PathBuf, i64)>,
    retries: BTreeMap<ObjectKey, DownloadRetryState>,
    total_requests_issued: u64,
    peak_concurrent: usize,
    cancelled: bool,
}

impl DownloadRequestScheduler {
    fn new(max_concurrent: usize, initial_backoff_ms: i64, max_backoff_ms: i64) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            initial_backoff_ms: initial_backoff_ms.max(1),
            max_backoff_ms: max_backoff_ms.max(initial_backoff_ms.max(1)),
            in_flight: BTreeMap::new(),
            retries: BTreeMap::new(),
            total_requests_issued: 0,
            peak_concurrent: 0,
            cancelled: false,
        }
    }

    fn compute_backoff_ms(initial_backoff_ms: i64, max_backoff_ms: i64, attempt_count: u64) -> i64 {
        let shift = attempt_count.saturating_sub(1).min(8) as u32;
        initial_backoff_ms
            .saturating_mul(1i64 << shift)
            .min(max_backoff_ms)
    }

    fn record_retry(&mut self, key: ObjectKey, now_ms: i64, reason: String) {
        let init = self.initial_backoff_ms;
        let max = self.max_backoff_ms;
        let entry = self.retries.entry(key).or_insert(DownloadRetryState {
            attempt_count: 0,
            next_retry_at_ms: now_ms,
            last_error: None,
        });
        entry.attempt_count = entry.attempt_count.saturating_add(1);
        let backoff = Self::compute_backoff_ms(init, max, entry.attempt_count);
        entry.next_retry_at_ms = now_ms.saturating_add(backoff);
        entry.last_error = Some(reason);
    }

    fn cancel_all(&mut self) {
        self.cancelled = true;
        self.in_flight.clear();
    }

    fn reset_cancellation(&mut self) {
        self.cancelled = false;
    }

    fn cancel_key(&mut self, key: &ObjectKey) {
        self.in_flight.remove(key);
        self.retries.remove(key);
    }

    fn mark_materialized(&mut self, key: &ObjectKey) {
        self.in_flight.remove(key);
        self.retries.remove(key);
    }

    /// Release slots for any previously requested items that finished
    /// downloading, encountered a download error, or disappeared.
    fn reap_completed<B: IcloudSystemBackend>(&mut self, backend: &B, now_ms: i64) {
        let keys: Vec<(ObjectKey, PathBuf, i64)> = self
            .in_flight
            .iter()
            .map(|(k, (p, ts))| (k.clone(), p.clone(), *ts))
            .collect();
        for (key, path, requested_at_ms) in keys {
            match backend.item_state(&path) {
                Ok(state) => {
                    if state.exists && state.download_status == DownloadAvailability::Current {
                        self.in_flight.remove(&key);
                        self.retries.remove(&key);
                    } else if let Some((kind, detail)) = state.downloading_error {
                        self.in_flight.remove(&key);
                        self.record_retry(key, now_ms, format!("{}: {}", kind.as_str(), detail));
                    } else if !state.exists || !state.is_downloading {
                        // On macOS iCloud, `is_downloading` can lag an
                        // acknowledged `start_downloading` call with no error;
                        // hold the slot briefly during startup grace before
                        // treating a silent non-starting request as stopped.
                        if now_ms.saturating_sub(requested_at_ms) < PLACEHOLDER_START_GRACE_MS {
                            continue;
                        }
                        self.in_flight.remove(&key);
                        self.record_retry(key, now_ms, "download_not_materialized".to_string());
                    }
                }
                Err(_) => {
                    self.in_flight.remove(&key);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn request_download<B: IcloudSystemBackend>(
        &mut self,
        backend: &B,
        key: &ObjectKey,
        path: &Path,
        container_root: &Path,
        min_free_bytes: u64,
        force_retry: bool,
        now_ms: i64,
    ) -> DownloadScheduleDecision {
        if self.cancelled {
            return DownloadScheduleDecision::Cancelled;
        }
        self.reap_completed(backend, now_ms);

        if let Ok(Some(avail)) = backend.available_disk_bytes(container_root) {
            if avail < min_free_bytes {
                self.in_flight.remove(key);
                self.record_retry(key.clone(), now_ms, "low_disk_space".to_string());
                return DownloadScheduleDecision::DeferredLowDiskSpace;
            }
        }

        if self.in_flight.contains_key(key) {
            if !force_retry {
                return DownloadScheduleDecision::AlreadyInFlight;
            }
            self.in_flight.remove(key);
        }
        if !force_retry {
            if let Some(retry) = self.retries.get(key) {
                if now_ms < retry.next_retry_at_ms {
                    return DownloadScheduleDecision::DeferredBackoff;
                }
            }
        }
        if self.in_flight.len() >= self.max_concurrent {
            return DownloadScheduleDecision::DeferredConcurrencyLimit;
        }

        match backend.start_downloading(path) {
            Ok(()) => {
                self.in_flight
                    .insert(key.clone(), (path.to_path_buf(), now_ms));
                self.total_requests_issued = self.total_requests_issued.saturating_add(1);
                self.peak_concurrent = self.peak_concurrent.max(self.in_flight.len());
                DownloadScheduleDecision::Requested
            }
            Err(err) => {
                let kind = match err {
                    IcloudError::QuotaExceeded => IcloudTransferErrorKind::QuotaExceeded,
                    IcloudError::Offline => IcloudTransferErrorKind::Offline,
                    IcloudError::LowDiskSpace => IcloudTransferErrorKind::LowDiskSpace,
                    IcloudError::PermissionDenied => IcloudTransferErrorKind::PermissionDenied,
                    IcloudError::Cancelled => IcloudTransferErrorKind::Cancelled,
                    _ => IcloudTransferErrorKind::Transient,
                };
                self.record_retry(key.clone(), now_ms, err.category_code().to_string());
                DownloadScheduleDecision::Failed(kind)
            }
        }
    }

    fn snapshot(&self) -> DownloadSchedulerSnapshot {
        DownloadSchedulerSnapshot {
            max_concurrent: self.max_concurrent,
            in_flight_count: self.in_flight.len(),
            in_flight_keys: self.in_flight.keys().cloned().collect(),
            backed_off_keys: self.retries.len(),
            total_requests_issued: self.total_requests_issued,
            peak_concurrent: self.peak_concurrent,
            cancelled: self.cancelled,
        }
    }
}

// -----------------------------------------------------------------------------
// Sibling Library Discovery Snapshot
// -----------------------------------------------------------------------------

/// Metadata discovered for one library directory under `v2/libraries/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLibrary {
    pub library_id: LibraryId,
    pub has_visible_objects: bool,
    pub has_placeholders: bool,
}

/// Container-wide discovery report under `v2/libraries/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiblingDiscoveryReport {
    pub bound_library_id: LibraryId,
    pub siblings: Vec<DiscoveredLibrary>,
    pub listing_complete: bool,
}

impl SiblingDiscoveryReport {
    pub fn is_ambiguous(&self) -> bool {
        !self.siblings.is_empty()
    }
}

// -----------------------------------------------------------------------------
// IcloudProvider<B>
// -----------------------------------------------------------------------------

#[derive(Clone)]
pub struct IcloudProviderConfig {
    pub max_concurrent_downloads: usize,
    pub min_free_space_bytes: u64,
    pub download_initial_backoff_ms: i64,
    pub download_max_backoff_ms: i64,
    pub clock_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl fmt::Debug for IcloudProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IcloudProviderConfig")
            .field("max_concurrent_downloads", &self.max_concurrent_downloads)
            .field("min_free_space_bytes", &self.min_free_space_bytes)
            .field(
                "download_initial_backoff_ms",
                &self.download_initial_backoff_ms,
            )
            .field("download_max_backoff_ms", &self.download_max_backoff_ms)
            .finish()
    }
}

impl Default for IcloudProviderConfig {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_DOWNLOADS,
            min_free_space_bytes: DEFAULT_MIN_FREE_SPACE_BYTES,
            download_initial_backoff_ms: DEFAULT_DOWNLOAD_INITIAL_BACKOFF_MS,
            download_max_backoff_ms: DEFAULT_DOWNLOAD_MAX_BACKOFF_MS,
            clock_ms: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }
}

#[derive(Debug, Clone)]
struct StagedTransferRecord {
    transfer_id: u64,
}

/// Real `SyncObjectProvider` adapter backed by an `IcloudSystemBackend`
/// (`MacOsIcloudBackend` in signed macOS production builds, or
/// `InjectedIcloudBackend` in isolated local tests).
pub struct IcloudProvider<B: IcloudSystemBackend> {
    backend: Arc<B>,
    container_root: PathBuf,
    canonical_container_root: PathBuf,
    library_id: LibraryId,
    bound_token: Arc<dyn OpaqueAccountToken>,
    local_staging_dir: PathBuf,
    config: IcloudProviderConfig,
    download_scheduler: Mutex<DownloadRequestScheduler>,
    staged_transfers: Mutex<BTreeMap<ObjectKey, StagedTransferRecord>>,
    unresolved_placeholders: Mutex<BTreeSet<ObjectKey>>,
    unconfirmed_objects: Mutex<BTreeSet<ObjectKey>>,
    discovery_issues: Mutex<BTreeMap<String, String>>,
    metrics: Mutex<ProviderMetrics>,
    coordinated_list_hash_reads: AtomicU64,
    coordinated_list_hash_bytes: AtomicU64,
    cancelled: Arc<AtomicBool>,
    external_cancelled: Mutex<Option<Arc<AtomicBool>>>,
    account_mismatch_observed: Arc<AtomicBool>,
    observed_established_target: AtomicBool,
    force_download_retry: AtomicBool,
    next_transfer_id: AtomicU64,
    #[cfg(test)]
    force_hard_link_error: Mutex<Option<std::io::ErrorKind>>,
}

impl<B: IcloudSystemBackend> IcloudProvider<B> {
    /// Construct a bound `IcloudProvider` for `library_id` from a sealed
    /// `ResolvedIcloudContainer` obtained through `resolve_icloud_container`
    /// or `bind_icloud_destination` / `confirm_icloud_account_switch`.
    /// Enforces explicit disclosure consent before querying account identity,
    /// verifies the container root exists and is not a symlink, and checks
    /// native object equality (`isEqual:`) against `bound_token`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backend: Arc<B>,
        resolved: ResolvedIcloudContainer,
        library_id: LibraryId,
        bound_token: Arc<dyn OpaqueAccountToken>,
        local_staging_dir: PathBuf,
        config: IcloudProviderConfig,
    ) -> Result<Self, IcloudError> {
        if !resolved.consent.has_provider_managed_disclosure() {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        if resolved.is_native != backend.is_native_production_backend() {
            return Err(IcloudError::ConsentRequired);
        }

        let container_root = resolved.root;
        let root_meta =
            fs::symlink_metadata(&container_root).map_err(|_| IcloudError::ContainerUnavailable)?;
        if root_meta.file_type().is_symlink() {
            return Err(IcloudError::SymlinkRejected);
        }
        if !root_meta.is_dir() {
            return Err(IcloudError::ContainerUnavailable);
        }
        let canonical_container_root =
            fs::canonicalize(&container_root).map_err(|e| sanitize_io_error(&e))?;

        let live = backend.current_account_token()?;
        match live {
            Some(ref tok) if tok.token_equals(bound_token.as_ref()) => {}
            Some(_) => return Err(IcloudError::AccountMismatch),
            None => return Err(IcloudError::AccountSignedOut),
        }

        let scheduler = DownloadRequestScheduler::new(
            config.max_concurrent_downloads,
            config.download_initial_backoff_ms,
            config.download_max_backoff_ms,
        );

        Ok(Self {
            backend,
            container_root,
            canonical_container_root,
            library_id,
            bound_token,
            local_staging_dir,
            config,
            download_scheduler: Mutex::new(scheduler),
            staged_transfers: Mutex::new(BTreeMap::new()),
            unresolved_placeholders: Mutex::new(BTreeSet::new()),
            unconfirmed_objects: Mutex::new(BTreeSet::new()),
            discovery_issues: Mutex::new(BTreeMap::new()),
            metrics: Mutex::new(ProviderMetrics::default()),
            coordinated_list_hash_reads: AtomicU64::new(0),
            coordinated_list_hash_bytes: AtomicU64::new(0),
            cancelled: Arc::new(AtomicBool::new(false)),
            external_cancelled: Mutex::new(None),
            account_mismatch_observed: Arc::new(AtomicBool::new(false)),
            observed_established_target: AtomicBool::new(false),
            force_download_retry: AtomicBool::new(false),
            next_transfer_id: AtomicU64::new(1),
            #[cfg(test)]
            force_hard_link_error: Mutex::new(None),
        })
    }

    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    pub fn bound_token(&self) -> &Arc<dyn OpaqueAccountToken> {
        &self.bound_token
    }

    pub fn is_native_production_backend(&self) -> bool {
        self.backend.is_native_production_backend()
    }

    pub fn set_force_download_retry(&self, force: bool) {
        self.force_download_retry.store(force, Ordering::Release);
    }

    #[cfg(test)]
    pub fn set_force_hard_link_error(&self, kind: Option<std::io::ErrorKind>) {
        *self
            .force_hard_link_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = kind;
    }

    pub fn container_root(&self) -> &Path {
        &self.container_root
    }

    /// Directory inside the ubiquity container (`<container_root>/Documents`)
    /// relative to which portable `v2/libraries/<library-id>/...` object keys
    /// are stored for cross-client macOS + iOS interoperability.
    pub fn documents_root(&self) -> PathBuf {
        self.container_root.join(ICLOUD_DOCUMENTS_SUBDIR)
    }

    pub fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn library_id(&self) -> &LibraryId {
        &self.library_id
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut sched) = self.download_scheduler.lock() {
            sched.cancel_all();
        }
    }

    pub fn reset_cancellation(&self) {
        self.cancelled.store(false, Ordering::Release);
        if let Ok(mut sched) = self.download_scheduler.lock() {
            sched.reset_cancellation();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel_download_key(&self, key: &ObjectKey) {
        if let Ok(mut sched) = self.download_scheduler.lock() {
            sched.cancel_key(key);
        }
    }

    pub fn account_mismatch_observed(&self) -> bool {
        self.account_mismatch_observed.load(Ordering::Acquire)
    }

    pub fn metrics(&self) -> ProviderMetrics {
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Separate telemetry for local coordinated SHA-256 verification reads
    /// performed during `list_prefix` (as distinct from `get` / `put` cloud
    /// payload transfers).
    pub fn list_hash_metrics(&self) -> (u64, u64) {
        (
            self.coordinated_list_hash_reads.load(Ordering::Acquire),
            self.coordinated_list_hash_bytes.load(Ordering::Acquire),
        )
    }

    pub fn reset_metrics(&self) {
        *self.metrics.lock().unwrap_or_else(|e| e.into_inner()) = ProviderMetrics::default();
        self.coordinated_list_hash_reads.store(0, Ordering::Release);
        self.coordinated_list_hash_bytes.store(0, Ordering::Release);
    }

    fn record_discovery_issue(&self, scope: impl Into<String>, reason: impl Into<String>) {
        if let Ok(mut map) = self.discovery_issues.lock() {
            map.insert(scope.into(), reason.into());
        }
    }

    fn clear_discovery_issues_for_prefix(&self, prefix: &str) {
        if let Ok(mut map) = self.discovery_issues.lock() {
            map.retain(|k, _| k != prefix && !k.starts_with(prefix));
        }
    }

    pub fn download_scheduler_snapshot(&self) -> DownloadSchedulerSnapshot {
        self.download_scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    pub fn unresolved_placeholder_keys(&self) -> Vec<ObjectKey> {
        self.unresolved_placeholders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Explicitly request a download for `key` through the bounded download
    /// scheduler (respecting concurrency cap, backoff, low-space, cancellation).
    pub fn request_placeholder_download(
        &self,
        key: &ObjectKey,
        force_retry: bool,
    ) -> Result<DownloadScheduleDecision, IcloudError> {
        self.check_operational()?;
        let path = self.resolve_safe_object_path_icloud(key)?;
        let now_ms = (self.config.clock_ms)();
        let mut sched = self
            .download_scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(sched.request_download(
            self.backend.as_ref(),
            key,
            &path,
            &self.container_root,
            self.config.min_free_space_bytes,
            force_retry,
            now_ms,
        ))
    }

    /// Inspect `<container_root>/Documents/v2/libraries/` for sibling libraries
    /// other than `self.library_id`, ignoring legacy files under `Documents/`
    /// outside `Documents/v2/libraries/`, non-canonical names, and symlinks.
    /// Always consults `backend.list_tree` even when the directory does not
    /// exist locally yet so pre-gather absence cannot masquerade as an empty
    /// complete container.
    pub fn discover_sibling_libraries_detailed(&self) -> Result<SiblingDiscoveryReport, IcloudError> {
        self.check_operational()?;
        if let Ok(mut map) = self.discovery_issues.lock() {
            map.remove("__siblings__");
        }
        let libs_dir = self.documents_root().join("v2").join("libraries");
        self.verify_no_symlinks_from_root(&libs_dir)?;

        let listing = match self.backend.list_tree(&self.container_root, &libs_dir) {
            Ok(l) => l,
            Err(err) => {
                self.record_discovery_issue(
                    "__siblings__",
                    format!("sibling_discovery_failed:{}", err.category_code()),
                );
                return Err(err);
            }
        };
        if !listing.listing_complete {
            self.record_discovery_issue("__siblings__", "incomplete_sibling_listing");
        }
        let mut discovered: BTreeMap<LibraryId, (bool, bool)> = BTreeMap::new();

        let guard_scope = format!("{}__mutation_guard__", ObjectKey::library_prefix(&self.library_id));
        let mut saw_target_placeholder = false;

        for entry in &listing.entries {
            if entry.is_symlink {
                self.record_discovery_issue("__siblings__", "symlink_in_sibling_listing");
                continue;
            }
            let Some(rest) = entry
                .relative_path
                .strip_prefix("Documents/v2/libraries/")
            else {
                continue;
            };
            let first_seg = rest.split('/').next().unwrap_or("");
            if first_seg.starts_with('.') && first_seg.ends_with(".icloud") {
                let logical = normalize_placeholder_relative_path(first_seg);
                if let Ok(lib_id) = LibraryId::parse(&logical) {
                    if lib_id == self.library_id {
                        saw_target_placeholder = true;
                    } else {
                        discovered.entry(lib_id).or_insert((false, false)).1 = true;
                    }
                }
                continue;
            }
            let Ok(lib_id) = LibraryId::parse(first_seg) else {
                continue;
            };
            if lib_id == self.library_id {
                continue;
            }
            let slot = discovered.entry(lib_id).or_insert((false, false));
            if !entry.is_directory {
                if entry.is_placeholder {
                    slot.1 = true;
                } else {
                    slot.0 = true;
                }
            }
        }

        if saw_target_placeholder {
            self.record_discovery_issue(&guard_scope, "remote_library_missing");
        } else if discovered.is_empty() {
            if let Ok(mut map) = self.discovery_issues.lock() {
                if map
                    .get(&guard_scope)
                    .is_some_and(|r| r == "ambiguous_sibling_libraries")
                {
                    map.remove(&guard_scope);
                }
            }
        }

        let siblings = discovered
            .into_iter()
            .map(|(library_id, (has_visible_objects, has_placeholders))| DiscoveredLibrary {
                library_id,
                has_visible_objects,
                has_placeholders,
            })
            .collect();

        Ok(SiblingDiscoveryReport {
            bound_library_id: self.library_id.clone(),
            siblings,
            listing_complete: listing.listing_complete,
        })
    }

    fn is_any_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self
                .external_cancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn check_operational(&self) -> Result<(), IcloudError> {
        if self.is_any_cancelled() {
            return Err(IcloudError::Cancelled);
        }
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        self.verify_account_live()
    }

    /// Re-verify live account identity against `self.bound_token` using native
    /// object equality (`isEqual:`). Sets `account_mismatch_observed` and
    /// cancels downloads immediately on mismatch or sign-out.
    pub fn verify_account_live(&self) -> Result<(), IcloudError> {
        let live = self.backend.current_account_token()?;
        match live {
            Some(tok) if tok.token_equals(self.bound_token.as_ref()) => Ok(()),
            Some(_) => {
                self.account_mismatch_observed.store(true, Ordering::Release);
                if let Ok(mut sched) = self.download_scheduler.lock() {
                    sched.cancel_all();
                }
                Err(IcloudError::AccountMismatch)
            }
            None => {
                self.account_mismatch_observed.store(true, Ordering::Release);
                if let Ok(mut sched) = self.download_scheduler.lock() {
                    sched.cancel_all();
                }
                Err(IcloudError::AccountSignedOut)
            }
        }
    }

    fn alloc_transfer_id(&self, key: &ObjectKey) -> u64 {
        let mut map = self
            .staged_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = map.get(key) {
            return rec.transfer_id;
        }
        let id = self.next_transfer_id.fetch_add(1, Ordering::AcqRel);
        map.insert(key.clone(), StagedTransferRecord { transfer_id: id });
        id
    }

    fn lookup_or_alloc_transfer_id(&self, key: &ObjectKey) -> u64 {
        self.alloc_transfer_id(key)
    }

    fn check_disk_headroom(&self, dir: &Path, required_bytes: u64) -> Result<(), IcloudError> {
        if let Ok(Some(avail)) = self.backend.available_disk_bytes(dir) {
            let needed = required_bytes.saturating_add(self.config.min_free_space_bytes);
            if avail < needed {
                return Err(IcloudError::LowDiskSpace);
            }
        }
        Ok(())
    }

    fn strip_container_prefix<'a>(&self, target: &'a Path) -> Result<(&Path, &'a Path), IcloudError> {
        if let Ok(rel) = target.strip_prefix(&self.container_root) {
            return Ok((&self.container_root, rel));
        }
        if let Ok(rel) = target.strip_prefix(&self.canonical_container_root) {
            return Ok((&self.canonical_container_root, rel));
        }
        Err(IcloudError::PathAliasingRejected)
    }

    fn verify_no_symlinks_from_root(&self, target: &Path) -> Result<(), IcloudError> {
        let (base_root, rel) = self.strip_container_prefix(target)?;
        let mut cursor = base_root.to_path_buf();
        let mut deepest_existing = base_root.to_path_buf();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    cursor.push(seg);
                    match fs::symlink_metadata(&cursor) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                return Err(IcloudError::SymlinkRejected);
                            }
                            deepest_existing = cursor.clone();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            // Remaining tail does not exist yet; verify ancestor containment.
                            break;
                        }
                        Err(e) => return Err(sanitize_io_error(&e)),
                    }
                }
                _ => return Err(IcloudError::PathAliasingRejected),
            }
        }
        let canon = fs::canonicalize(&deepest_existing).map_err(|e| sanitize_io_error(&e))?;
        if !canon.starts_with(&self.canonical_container_root) {
            return Err(IcloudError::PathAliasingRejected);
        }
        Ok(())
    }

    /// Verify that a coordinator-supplied path has the exact same container-relative
    /// path as `expected_target` BEFORE creating any parent directories.
    fn assert_coordinated_path_matches_relative(
        &self,
        expected_target: &Path,
        coord_path: &Path,
    ) -> Result<(), IcloudError> {
        let (_, expected_rel) = self.strip_container_prefix(expected_target)?;
        let (_, coord_rel) = self.strip_container_prefix(coord_path)?;
        if coord_rel != expected_rel {
            return Err(IcloudError::PathAliasingRejected);
        }
        if coord_path.file_name().is_none() || coord_path.file_name() != expected_target.file_name()
        {
            return Err(IcloudError::PathAliasingRejected);
        }
        self.verify_no_symlinks_from_root(coord_path)
    }

    /// Strict post-parent check proving `coord_path` resolves to the exact
    /// expected parent directory and filename under this library's v2 namespace.
    fn assert_exact_coordinated_path(
        &self,
        expected_target: &Path,
        coord_path: &Path,
    ) -> Result<(), IcloudError> {
        self.assert_coordinated_path_matches_relative(expected_target, coord_path)?;
        let (Some(exp_parent), Some(coord_parent)) = (expected_target.parent(), coord_path.parent())
        else {
            return Err(IcloudError::PathAliasingRejected);
        };
        let exp_canon = fs::canonicalize(exp_parent).map_err(|e| sanitize_io_error(&e))?;
        let coord_canon = fs::canonicalize(coord_parent).map_err(|e| sanitize_io_error(&e))?;
        if coord_canon != exp_canon {
            return Err(IcloudError::PathAliasingRejected);
        }
        let expected_lib_root = self
            .canonical_container_root
            .join(ICLOUD_DOCUMENTS_SUBDIR)
            .join("v2")
            .join("libraries")
            .join(self.library_id.as_str());
        if !coord_canon.starts_with(&expected_lib_root) {
            return Err(IcloudError::PathAliasingRejected);
        }
        Ok(())
    }

    fn resolve_safe_object_path_icloud(&self, key: &ObjectKey) -> Result<PathBuf, IcloudError> {
        if key.library_id() != &self.library_id {
            return Err(IcloudError::PathAliasingRejected);
        }
        let rel = key.as_str();
        let path = self.documents_root().join(&rel);
        self.verify_no_symlinks_from_root(&path)?;
        Ok(path)
    }

    fn resolve_safe_object_path(&self, key: &ObjectKey) -> ProviderResult<PathBuf> {
        self.resolve_safe_object_path_icloud(key)
            .map_err(|e| map_icloud_to_provider_err(key, e))
    }

    fn ensure_parent_dirs_no_symlink(&self, file_path: &Path) -> Result<(), IcloudError> {
        let Some(parent) = file_path.parent() else {
            return Err(IcloudError::PathAliasingRejected);
        };
        let (base_root, rel) = self.strip_container_prefix(parent)?;
        let mut cursor = base_root.to_path_buf();
        for comp in rel.components() {
            let Component::Normal(seg) = comp else {
                return Err(IcloudError::PathAliasingRejected);
            };
            cursor.push(seg);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(IcloudError::SymlinkRejected);
                    }
                    if !meta.is_dir() {
                        return Err(IcloudError::PathAliasingRejected);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&cursor).or_else(|create_err| {
                        if create_err.kind() == std::io::ErrorKind::AlreadyExists {
                            let meta = fs::symlink_metadata(&cursor)
                                .map_err(|me| sanitize_io_error(&me))?;
                            if meta.file_type().is_symlink() {
                                return Err(IcloudError::SymlinkRejected);
                            }
                            if !meta.is_dir() {
                                return Err(IcloudError::PathAliasingRejected);
                            }
                            Ok(())
                        } else {
                            Err(sanitize_io_error(&create_err))
                        }
                    })?;
                }
                Err(e) => return Err(sanitize_io_error(&e)),
            }
        }
        let canon = fs::canonicalize(&cursor).map_err(|e| sanitize_io_error(&e))?;
        let expected_lib_root = self
            .canonical_container_root
            .join(ICLOUD_DOCUMENTS_SUBDIR)
            .join("v2")
            .join("libraries")
            .join(self.library_id.as_str());
        if !canon.starts_with(&expected_lib_root) {
            return Err(IcloudError::PathAliasingRejected);
        }
        Ok(())
    }

    /// Stream-hash a materialized regular file inside a short coordinated read,
    /// using `O_NOFOLLOW` and verifying `FileIdentity` stability across the fd.
    fn coordinated_hash_file_with_identity(
        &self,
        target_path: &Path,
        expected_identity: Option<FileIdentity>,
    ) -> Result<(ObjectMeta, FileIdentity), IcloudError> {
        let mut computed: Option<(ObjectMeta, FileIdentity)> = None;
        self.backend
            .coordinate_read(target_path, true, &mut |coord_path| {
                self.check_operational()?;
                self.assert_exact_coordinated_path(target_path, coord_path)?;
                let (mut file, fd_id) = open_regular_file_nofollow(coord_path)?;
                if let Some(expected) = expected_identity {
                    if fd_id != expected {
                        return Err(IcloudError::Io {
                            code: "file_identity_changed_mid_read".to_string(),
                        });
                    }
                }
                let obj_meta = stream_hash_open_file(&mut file)?;
                if obj_meta.byte_length != fd_id.byte_length {
                    return Err(IcloudError::Io {
                        code: "file_identity_changed_mid_read".to_string(),
                    });
                }
                computed = Some((obj_meta, fd_id));
                Ok(())
            })?;
        computed.ok_or_else(|| IcloudError::CoordinatorFailed {
            code: "accessor_not_invoked".to_string(),
        })
    }

    fn verify_existing_for_put(
        &self,
        key: &ObjectKey,
        target_path: &Path,
        attempted_meta: &ObjectMeta,
        state: &UbiquitousItemState,
    ) -> ProviderResult<PutOutcome> {
        if state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if state.has_unresolved_conflicts {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::UnresolvedConflict,
            ));
        }
        if state.downloading_error.is_some() {
            self.record_placeholder(key);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "occupied key has unresolved icloud downloading error".to_string(),
            });
        }
        if state.download_status != DownloadAvailability::Current || state.is_downloading {
            // Occupied by an evicted/placeholder or stale `Downloaded` remote
            // object: request download and fail transiently so we NEVER
            // overwrite different bytes or trust a stale local copy!
            self.record_placeholder(key);
            let _ = self.request_placeholder_download(
                key,
                self.force_download_retry.load(Ordering::Acquire),
            );
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "occupied key is currently an unresolved or stale icloud object"
                    .to_string(),
            });
        }
        if !state.is_regular_file && state.exists {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::PathAliasingRejected,
            ));
        }

        let (existing_meta, fd_id) = self
            .coordinated_hash_file_with_identity(target_path, state.file_identity)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        if existing_meta != *attempted_meta {
            return Err(ProviderError::OccupiedKeyConflict {
                key: Box::new(key.clone()),
                existing: Box::new(existing_meta),
                attempted: Box::new(attempted_meta.clone()),
            });
        }

        // Re-check asynchronous upload/download state AND file identity OUTSIDE coordination.
        let fresh_state = self
            .backend
            .item_state(target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if fresh_state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if fresh_state.has_unresolved_conflicts {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::UnresolvedConflict,
            ));
        }
        if fresh_state.file_identity != Some(fd_id) {
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "file_identity_changed_mid_verification".to_string(),
            });
        }
        if fresh_state.downloading_error.is_some()
            || fresh_state.download_status != DownloadAvailability::Current
            || fresh_state.is_downloading
        {
            self.record_placeholder(key);
            let _ = self.request_placeholder_download(
                key,
                self.force_download_retry.load(Ordering::Acquire),
            );
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "occupied key became unresolved during verification".to_string(),
            });
        }
        if is_confirmed_current(&fresh_state) {
            self.observed_established_target
                .store(true, Ordering::Release);
            return Ok(PutOutcome::AlreadyConfirmed {
                meta: existing_meta,
            });
        }

        let transfer_id = self.lookup_or_alloc_transfer_id(key);
        if fresh_state.uploading_error.is_some() {
            Ok(PutOutcome::Staged {
                transfer_id,
                meta: existing_meta,
            })
        } else {
            Ok(PutOutcome::AlreadyStaged {
                transfer_id,
                meta: existing_meta,
            })
        }
    }

    fn record_placeholder(&self, key: &ObjectKey) {
        if let Ok(mut set) = self.unresolved_placeholders.lock() {
            set.insert(key.clone());
        }
    }

    fn clear_placeholder(&self, key: &ObjectKey) {
        if let Ok(mut set) = self.unresolved_placeholders.lock() {
            set.remove(key);
        }
        if let Ok(mut sched) = self.download_scheduler.lock() {
            sched.mark_materialized(key);
        }
    }

    /// Core shared immutable placement from a local verified staging file
    /// outside the iCloud container.
    fn place_immutable_from_verified_temp(
        &self,
        key: &ObjectKey,
        temp_path: &Path,
        attempted_meta: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        let target_path = self.resolve_safe_object_path(key)?;
        self.check_disk_headroom(&self.container_root, attempted_meta.byte_length)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        // Check existing item state OUTSIDE file coordination first.
        let pre_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if pre_state.exists || icloud_placeholder_path(&target_path).is_some_and(|p| p.exists()) {
            return self.verify_existing_for_put(key, &target_path, attempted_meta, &pre_state);
        }

        // Re-verify live account before taking coordinator write lock.
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        enum WriteRace {
            Created,
            AlreadyExists,
            PlaceholderExists,
        }

        let mut outcome_flag = WriteRace::Created;
        let write_res = self
            .backend
            .coordinate_write(&target_path, false, &mut |coord_path| {
                self.check_operational()?;
                self.assert_coordinated_path_matches_relative(&target_path, coord_path)?;
                self.assert_target_and_no_visible_sibling_library(
                    self.observed_established_target.load(Ordering::Acquire),
                )?;
                self.ensure_parent_dirs_no_symlink(coord_path)?;
                self.assert_exact_coordinated_path(&target_path, coord_path)?;

                if icloud_placeholder_path(coord_path).is_some_and(|p| p.exists()) {
                    outcome_flag = WriteRace::PlaceholderExists;
                    return Ok(());
                }

                match fs::symlink_metadata(coord_path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(IcloudError::SymlinkRejected);
                        }
                        outcome_flag = WriteRace::AlreadyExists;
                        return Ok(());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(sanitize_io_error(&e)),
                }

                // Atomic exclusive placement ONLY (never stream directly into
                // the final immutable filename and never unlink `coord_path`
                // on error!). Try `hard_link` first, falling back on macOS
                // `PermissionDenied` to atomic `renamex_np(..., RENAME_EXCL)`.
                let link_res = {
                    #[cfg(test)]
                    {
                        if let Some(forced) = *self
                            .force_hard_link_error
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                        {
                            Err(std::io::Error::from(forced))
                        } else {
                            fs::hard_link(temp_path, coord_path)
                        }
                    }
                    #[cfg(not(test))]
                    {
                        fs::hard_link(temp_path, coord_path)
                    }
                };

                match link_res {
                    Ok(()) => {
                        outcome_flag = WriteRace::Created;
                        Ok(())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        outcome_flag = WriteRace::AlreadyExists;
                        Ok(())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        #[cfg(target_os = "macos")]
                        {
                            match macos_rename_exclusive(temp_path, coord_path)? {
                                ExclusiveRenameOutcome::Created => {
                                    outcome_flag = WriteRace::Created;
                                    Ok(())
                                }
                                ExclusiveRenameOutcome::AlreadyExists => {
                                    outcome_flag = WriteRace::AlreadyExists;
                                    Ok(())
                                }
                            }
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            let _ = e;
                            Err(IcloudError::Io {
                                code: "atomic_exclusive_placement_failed".to_string(),
                            })
                        }
                    }
                    Err(_) => Err(IcloudError::Io {
                        code: "atomic_exclusive_placement_failed".to_string(),
                    }),
                }
            });

        write_res.map_err(|e| map_icloud_to_provider_err(key, e))?;

        match outcome_flag {
            WriteRace::PlaceholderExists => {
                self.record_placeholder(key);
                let _ = self.request_placeholder_download(
                    key,
                    self.force_download_retry.load(Ordering::Acquire),
                );
                Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "occupied key became an unresolved icloud placeholder".to_string(),
                })
            }
            WriteRace::AlreadyExists => {
                let fresh_state = self
                    .backend
                    .item_state(&target_path)
                    .map_err(|e| map_icloud_to_provider_err(key, e))?;
                self.verify_existing_for_put(key, &target_path, attempted_meta, &fresh_state)
            }
            WriteRace::Created => {
                let transfer_id = self.alloc_transfer_id(key);
                if let Ok(mut m) = self.metrics.lock() {
                    m.put_requests += 1;
                    m.put_bytes += attempted_meta.byte_length;
                    m.put_keys.push((key.clone(), attempted_meta.byte_length));
                }
                // NEVER infer upload confirmation from local file creation!
                Ok(PutOutcome::Staged {
                    transfer_id,
                    meta: attempted_meta.clone(),
                })
            }
        }
    }
    /// Bounded, non-recursive check of direct entries under
    /// `Documents/v2/libraries/` (zero full-library tree walk, zero global
    /// lock) verifying:
    /// 1. No unexpected sibling v2 library folder or `.lib.icloud` placeholder
    ///    is visible.
    /// 2. The bound target library itself is not replaced by a `.default.icloud`
    ///    placeholder.
    /// 3. When `require_target_dir_present` is true (an established target was
    ///    already observed in this pass), the bound target directory still
    ///    exists as a real directory so `ensure_parent_dirs_no_symlink` cannot
    ///    silently recreate a vanished library.
    fn assert_target_and_no_visible_sibling_library(
        &self,
        require_target_dir_present: bool,
    ) -> Result<(), IcloudError> {
        let guard_scope = format!(
            "{}__mutation_guard__",
            ObjectKey::library_prefix(&self.library_id)
        );
        let libs_dir = self.documents_root().join("v2").join("libraries");
        match fs::symlink_metadata(&libs_dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if require_target_dir_present {
                    self.record_discovery_issue(&guard_scope, "remote_library_missing");
                    return Err(IcloudError::RemoteLibraryMissing);
                }
                if let Ok(mut map) = self.discovery_issues.lock() {
                    map.remove(&guard_scope);
                }
                return Ok(());
            }
            Err(e) => return Err(sanitize_io_error(&e)),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(IcloudError::SymlinkRejected);
                }
                if !meta.is_dir() {
                    return Err(IcloudError::PathAliasingRejected);
                }
            }
        }
        let read_dir = fs::read_dir(&libs_dir).map_err(|e| sanitize_io_error(&e))?;
        let mut saw_real_target_dir = false;
        let mut saw_target_placeholder = false;
        for entry_res in read_dir {
            let entry = entry_res.map_err(|e| sanitize_io_error(&e))?;
            let raw_name = entry.file_name();
            let Some(name) = raw_name.to_str() else {
                continue;
            };
            if name.starts_with('.') && name.ends_with(".icloud") {
                let logical = normalize_placeholder_relative_path(name);
                if let Ok(lib_id) = LibraryId::parse(&logical) {
                    if lib_id != self.library_id {
                        self.record_discovery_issue(&guard_scope, "ambiguous_sibling_libraries");
                        return Err(IcloudError::AmbiguousSiblingLibraries);
                    }
                    saw_target_placeholder = true;
                }
                continue;
            }
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            let Ok(lib_id) = LibraryId::parse(name) else {
                continue;
            };
            if lib_id != self.library_id {
                self.record_discovery_issue(&guard_scope, "ambiguous_sibling_libraries");
                return Err(IcloudError::AmbiguousSiblingLibraries);
            }
            let meta = fs::symlink_metadata(entry.path()).map_err(|e| sanitize_io_error(&e))?;
            if meta.file_type().is_symlink() {
                return Err(IcloudError::SymlinkRejected);
            }
            if !meta.is_dir() {
                return Err(IcloudError::PathAliasingRejected);
            }
            saw_real_target_dir = true;
        }
        if saw_target_placeholder || (require_target_dir_present && !saw_real_target_dir) {
            self.record_discovery_issue(&guard_scope, "remote_library_missing");
            return Err(IcloudError::RemoteLibraryMissing);
        }
        if let Ok(mut map) = self.discovery_issues.lock() {
            map.remove(&guard_scope);
        }
        Ok(())
    }
}

impl<B: IcloudSystemBackend> SyncObjectProvider for IcloudProvider<B> {
    fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if matches!(key, ObjectKey::Blob { .. }) {
            check_blob_payload_allowed(key, bytes).map_err(|e| ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: e.to_string(),
            })?;
        } else if matches!(
            key,
            ObjectKey::Manifest { .. }
                | ObjectKey::Chunk { .. }
                | ObjectKey::MigrationBaseline { .. }
        ) {
            reject_draft_mode_in_icloud_payload(key, bytes)?;
            if matches!(key, ObjectKey::MigrationBaseline { .. }) {
                reject_non_provider_managed_baseline_in_icloud(key, bytes)?;
            }
        }

        let attempted_meta = ObjectMeta::from_bytes(bytes);
        self.check_disk_headroom(&self.local_staging_dir, attempted_meta.byte_length)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        fs::create_dir_all(&self.local_staging_dir)
            .map_err(|e| map_icloud_to_provider_err(key, sanitize_io_error(&e)))?;

        let temp_path = self
            .local_staging_dir
            .join(format!("stage-{}.tmp", Uuid::new_v4()));
        let write_temp = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_temp {
            let _ = fs::remove_file(&temp_path);
            return Err(map_icloud_to_provider_err(key, sanitize_io_error(&err)));
        }

        let res = self.place_immutable_from_verified_temp(key, &temp_path, &attempted_meta);
        let _ = fs::remove_file(&temp_path);
        res
    }

    fn put_immutable_file(
        &mut self,
        key: &ObjectKey,
        path: &Path,
        expected: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if !matches!(key, ObjectKey::Blob { .. }) {
            return Err(ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: "put_immutable_file_requires_blob_key".to_string(),
            });
        }

        // Stream-verify source file (length, SHA-256, non-SQLite header) into a
        // private temp file outside the iCloud container using 64 KiB buffers.
        let src_meta = fs::symlink_metadata(path)
            .map_err(|e| map_icloud_to_provider_err(key, sanitize_io_error(&e)))?;
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }

        verify_blob_file_streaming(key, path, &expected.digest, expected.byte_length).map_err(
            |e| ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: sanitize_detail(&e.to_string()),
            },
        )?;

        self.check_disk_headroom(&self.local_staging_dir, expected.byte_length)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        fs::create_dir_all(&self.local_staging_dir)
            .map_err(|e| map_icloud_to_provider_err(key, sanitize_io_error(&e)))?;

        let temp_path = self
            .local_staging_dir
            .join(format!("stage-{}.tmp", Uuid::new_v4()));
        let copy_res = stream_copy_and_verify(path, &temp_path, expected);
        if let Err(err) = copy_res {
            let _ = fs::remove_file(&temp_path);
            return Err(map_icloud_to_provider_err(key, err));
        }

        let res = self.place_immutable_from_verified_temp(key, &temp_path, expected);
        let _ = fs::remove_file(&temp_path);
        res
    }

    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
        if let Ok(mut m) = self.metrics.lock() {
            m.confirmation_status_requests += 1;
        }
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let target_path = self.resolve_safe_object_path(key)?;

        // Observe upload status asynchronously OUTSIDE file coordination!
        let pre_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        if pre_state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if !pre_state.exists {
            if icloud_placeholder_path(&target_path).is_some_and(|p| p.exists()) {
                self.record_placeholder(key);
                let _ = self.request_placeholder_download(
                    key,
                    self.force_download_retry.load(Ordering::Acquire),
                );
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "placeholder_pending: item is an unresolved icloud placeholder"
                        .to_string(),
                });
            }
            return Ok(ConfirmationStatus::Missing);
        }

        let transfer_id = self.lookup_or_alloc_transfer_id(key);

        if pre_state.has_unresolved_conflicts {
            return Ok(ConfirmationStatus::Failed {
                transfer_id,
                reason: "unresolved_conflict".to_string(),
            });
        }
        if let Some((kind, ref detail)) = pre_state.uploading_error {
            return Ok(ConfirmationStatus::Failed {
                transfer_id,
                reason: format!("{}: {}", kind.as_str(), sanitize_detail(detail)),
            });
        }
        if let Some((kind, ref detail)) = pre_state.downloading_error {
            self.record_placeholder(key);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: format!(
                    "downloading_error_{}: {}",
                    kind.as_str(),
                    sanitize_detail(detail)
                ),
            });
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            // Item is evicted / placeholder or stale `Downloaded`; cannot
            // verify current bytes until materialized as `Current`.
            self.record_placeholder(key);
            let _ = self.request_placeholder_download(
                key,
                self.force_download_retry.load(Ordering::Acquire),
            );
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "placeholder_pending: item not current locally".to_string(),
            });
        }
        if !pre_state.is_regular_file {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::PathAliasingRejected,
            ));
        }

        // Verify actual bytes via a short coordinated read bound to `FileIdentity`.
        let (actual_meta, fd_id) = self
            .coordinated_hash_file_with_identity(&target_path, pre_state.file_identity)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        // Re-verify live account AND post-read asynchronous iCloud state + FileIdentity!
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let post_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if post_state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if post_state.has_unresolved_conflicts {
            return Ok(ConfirmationStatus::Failed {
                transfer_id,
                reason: "unresolved_conflict".to_string(),
            });
        }
        if let Some((kind, ref detail)) = post_state.uploading_error {
            return Ok(ConfirmationStatus::Failed {
                transfer_id,
                reason: format!("{}: {}", kind.as_str(), sanitize_detail(detail)),
            });
        }
        if post_state.file_identity != Some(fd_id) {
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "file_identity_changed_mid_verification".to_string(),
            });
        }
        if post_state.downloading_error.is_some()
            || post_state.download_status != DownloadAvailability::Current
            || post_state.is_downloading
        {
            self.record_placeholder(key);
            let _ = self.request_placeholder_download(
                key,
                self.force_download_retry.load(Ordering::Acquire),
            );
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "placeholder_pending: state changed during verification".to_string(),
            });
        }

        if is_confirmed_current(&pre_state) && is_confirmed_current(&post_state) {
            self.observed_established_target
                .store(true, Ordering::Release);
            self.clear_placeholder(key);
            Ok(ConfirmationStatus::Confirmed { meta: actual_meta })
        } else {
            Ok(ConfirmationStatus::Staged {
                transfer_id,
                meta: actual_meta,
            })
        }
    }

    fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
        if let Ok(mut m) = self.metrics.lock() {
            m.head_requests += 1;
        }
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let target_path = self.resolve_safe_object_path(key)?;

        let pre_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if pre_state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if pre_state.has_unresolved_conflicts {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::UnresolvedConflict,
            ));
        }
        if !pre_state.exists {
            if icloud_placeholder_path(&target_path).is_some_and(|p| p.exists()) {
                self.record_placeholder(key);
                let _ = self.request_placeholder_download(
                    key,
                    self.force_download_retry.load(Ordering::Acquire),
                );
            }
            return Ok(None);
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            self.record_placeholder(key);
            let _ = self.request_placeholder_download(
                key,
                self.force_download_retry.load(Ordering::Acquire),
            );
            if pre_state.downloading_error.is_some() {
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "downloading_error".to_string(),
                });
            }
            return Ok(None);
        }
        if pre_state.downloading_error.is_some() {
            self.record_placeholder(key);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "downloading_error".to_string(),
            });
        }
        // NEVER treat a locally staged-only or actively uploading file as remotely confirmed!
        if !is_confirmed_current(&pre_state) {
            return Ok(None);
        }

        let (meta, fd_id) = self
            .coordinated_hash_file_with_identity(&target_path, pre_state.file_identity)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let post_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if post_state.file_identity != Some(fd_id) || !is_confirmed_current(&post_state) {
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "state_changed_mid_verification".to_string(),
            });
        }
        self.observed_established_target
            .store(true, Ordering::Release);
        self.clear_placeholder(key);
        Ok(Some(meta))
    }

    fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let target_path = self.resolve_safe_object_path(key)?;

        let pre_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if pre_state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if pre_state.has_unresolved_conflicts {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::UnresolvedConflict,
            ));
        }
        if !pre_state.exists {
            if icloud_placeholder_path(&target_path).is_some_and(|p| p.exists()) {
                self.record_placeholder(key);
                let decision = self
                    .request_placeholder_download(
                        key,
                        self.force_download_retry.load(Ordering::Acquire),
                    )
                    .map_err(|e| map_icloud_to_provider_err(key, e))?;
                return Err(map_placeholder_schedule_decision(key, decision));
            }
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            self.record_placeholder(key);
            let decision = self
                .request_placeholder_download(
                    key,
                    self.force_download_retry.load(Ordering::Acquire),
                )
                .map_err(|e| map_icloud_to_provider_err(key, e))?;
            if let Some((kind, ref detail)) = pre_state.downloading_error {
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: format!(
                        "downloading_error_{}: {}",
                        kind.as_str(),
                        sanitize_detail(detail)
                    ),
                });
            }
            return Err(map_placeholder_schedule_decision(key, decision));
        }
        if let Some((kind, ref detail)) = pre_state.downloading_error {
            self.record_placeholder(key);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: format!(
                    "downloading_error_{}: {}",
                    kind.as_str(),
                    sanitize_detail(detail)
                ),
            });
        }
        if !is_confirmed_current(&pre_state) {
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        }

        let is_metadata = !matches!(key, ObjectKey::Blob { .. });
        let mut out_bytes: Option<(Vec<u8>, FileIdentity)> = None;
        self.backend
            .coordinate_read(&target_path, true, &mut |coord_path| {
                self.check_operational()?;
                self.assert_exact_coordinated_path(&target_path, coord_path)?;
                let (mut f, fd_id) = open_regular_file_nofollow(coord_path)?;
                if let Some(expected) = pre_state.file_identity {
                    if fd_id != expected {
                        return Err(IcloudError::Io {
                            code: "file_identity_changed_mid_read".to_string(),
                        });
                    }
                }
                if is_metadata && fd_id.byte_length > MAX_METADATA_OBJECT_BYTES as u64 {
                    return Err(IcloudError::Io {
                        code: "metadata_exceeds_limit".to_string(),
                    });
                }
                let mut buf =
                    Vec::with_capacity((fd_id.byte_length as usize).min(STREAM_BUFFER_BYTES));
                let mut chunk = vec![0u8; STREAM_BUFFER_BYTES];
                loop {
                    let n = f.read(&mut chunk).map_err(|e| sanitize_io_error(&e))?;
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if is_metadata && buf.len() > MAX_METADATA_OBJECT_BYTES {
                        return Err(IcloudError::Io {
                            code: "metadata_exceeds_limit".to_string(),
                        });
                    }
                }
                if buf.len() as u64 != fd_id.byte_length {
                    return Err(IcloudError::Io {
                        code: "file_identity_changed_mid_read".to_string(),
                    });
                }
                out_bytes = Some((buf, fd_id));
                Ok(())
            })
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        // Re-verify live account AND post-read iCloud state + FileIdentity before returning bytes.
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let (bytes, fd_id) = out_bytes.ok_or_else(|| ProviderError::Transient {
            key: Box::new(key.clone()),
            reason: "coordinator_accessor_not_invoked".to_string(),
        })?;
        let post_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if post_state.file_identity != Some(fd_id) || !is_confirmed_current(&post_state) {
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "state_changed_mid_read".to_string(),
            });
        }
        self.observed_established_target
            .store(true, Ordering::Release);
        self.clear_placeholder(key);
        if let Ok(mut m) = self.metrics.lock() {
            m.get_requests += 1;
            m.get_bytes += bytes.len() as u64;
            m.read_keys.push((key.clone(), bytes.len() as u64));
        }
        Ok(bytes)
    }

    fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        let target_path = self.resolve_safe_object_path(key)?;

        let pre_state = self
            .backend
            .item_state(&target_path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        if pre_state.is_symlink {
            return Err(map_icloud_to_provider_err(key, IcloudError::SymlinkRejected));
        }
        if pre_state.has_unresolved_conflicts {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::UnresolvedConflict,
            ));
        }
        if !pre_state.exists {
            if icloud_placeholder_path(&target_path).is_some_and(|p| p.exists()) {
                self.record_placeholder(key);
                let decision = self
                    .request_placeholder_download(
                        key,
                        self.force_download_retry.load(Ordering::Acquire),
                    )
                    .map_err(|e| map_icloud_to_provider_err(key, e))?;
                return Err(map_placeholder_schedule_decision(key, decision));
            }
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            self.record_placeholder(key);
            let decision = self
                .request_placeholder_download(
                    key,
                    self.force_download_retry.load(Ordering::Acquire),
                )
                .map_err(|e| map_icloud_to_provider_err(key, e))?;
            if let Some((kind, ref detail)) = pre_state.downloading_error {
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: format!(
                        "downloading_error_{}: {}",
                        kind.as_str(),
                        sanitize_detail(detail)
                    ),
                });
            }
            return Err(map_placeholder_schedule_decision(key, decision));
        }
        if let Some((kind, ref detail)) = pre_state.downloading_error {
            self.record_placeholder(key);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: format!(
                    "downloading_error_{}: {}",
                    kind.as_str(),
                    sanitize_detail(detail)
                ),
            });
        }
        if !is_confirmed_current(&pre_state) {
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        }

        if let Some(dest_parent) = dest.parent() {
            let expected_size = pre_state.file_size.unwrap_or(0);
            self.check_disk_headroom(dest_parent, expected_size)
                .map_err(|e| map_icloud_to_provider_err(key, e))?;
        }

        let mut total_written: Option<(u64, FileIdentity)> = None;
        let read_res = self
            .backend
            .coordinate_read(&target_path, true, &mut |coord_path| {
                self.check_operational()?;
                self.assert_exact_coordinated_path(&target_path, coord_path)?;
                let (mut input, fd_id) = open_regular_file_nofollow(coord_path)?;
                if let Some(expected) = pre_state.file_identity {
                    if fd_id != expected {
                        return Err(IcloudError::Io {
                            code: "file_identity_changed_mid_read".to_string(),
                        });
                    }
                }
                let mut output = File::create(dest).map_err(|e| sanitize_io_error(&e))?;
                let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
                let mut total = 0u64;
                loop {
                    let n = input.read(&mut buf).map_err(|e| sanitize_io_error(&e))?;
                    if n == 0 {
                        break;
                    }
                    output
                        .write_all(&buf[..n])
                        .map_err(|e| sanitize_io_error(&e))?;
                    total = total.saturating_add(n as u64);
                }
                output.flush().map_err(|e| sanitize_io_error(&e))?;
                if total != fd_id.byte_length {
                    return Err(IcloudError::Io {
                        code: "file_identity_changed_mid_read".to_string(),
                    });
                }
                total_written = Some((total, fd_id));
                Ok(())
            });
        if let Err(err) = read_res {
            let _ = fs::remove_file(dest);
            return Err(map_icloud_to_provider_err(key, err));
        }

        if let Err(err) = self.check_operational() {
            let _ = fs::remove_file(dest);
            return Err(map_icloud_to_provider_err(key, err));
        }

        let (written, fd_id) = total_written.ok_or_else(|| {
            let _ = fs::remove_file(dest);
            ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "coordinator_accessor_not_invoked".to_string(),
            }
        })?;
        let post_state = match self.backend.item_state(&target_path) {
            Ok(s) => s,
            Err(err) => {
                let _ = fs::remove_file(dest);
                return Err(map_icloud_to_provider_err(key, err));
            }
        };
        if post_state.file_identity != Some(fd_id) || !is_confirmed_current(&post_state) {
            let _ = fs::remove_file(dest);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "state_changed_mid_read".to_string(),
            });
        }
        self.observed_established_target
            .store(true, Ordering::Release);
        self.clear_placeholder(key);
        if let Ok(mut m) = self.metrics.lock() {
            m.get_requests += 1;
            m.get_bytes += written;
            m.read_keys.push((key.clone(), written));
        }
        Ok(written)
    }

    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
        if let Ok(mut m) = self.metrics.lock() {
            m.list_requests += 1;
        }
        validate_scoped_prefix(&self.library_id, prefix)?;
        self.check_operational().map_err(|e| ProviderError::Transient {
            key: Box::new(ObjectKey::blob(
                self.library_id.clone(),
                Sha256Digest::from_bytes(&[]),
            )),
            reason: e.category_code().to_string(),
        })?;

        self.clear_discovery_issues_for_prefix(prefix);

        let trimmed = prefix.trim_end_matches('/');
        let dir_path = self.documents_root().join(trimmed);
        self.verify_no_symlinks_from_root(&dir_path).map_err(|e| {
            ProviderError::InvalidPrefix {
                prefix: format!("rejected({}): {prefix}", e.category_code()),
            }
        })?;

        let listing = match self.backend.list_tree(&self.container_root, &dir_path) {
            Ok(l) => l,
            Err(err) => {
                self.record_discovery_issue(
                    prefix,
                    format!("list_tree_failed:{}", err.category_code()),
                );
                return Err(ProviderError::Transient {
                    key: Box::new(ObjectKey::blob(
                        self.library_id.clone(),
                        Sha256Digest::from_bytes(&[]),
                    )),
                    reason: err.category_code().to_string(),
                });
            }
        };

        if !listing.listing_complete {
            self.record_discovery_issue(prefix, "incomplete_listing");
        }

        // Refresh placeholder and unconfirmed-object tracking under `prefix`.
        if let Ok(mut ph) = self.unresolved_placeholders.lock() {
            ph.retain(|k| !k.as_str().starts_with(prefix));
        }
        if let Ok(mut unconf) = self.unconfirmed_objects.lock() {
            unconf.retain(|k| !k.as_str().starts_with(prefix));
        }

        let force_retry = self.force_download_retry.load(Ordering::Acquire);
        let mut results: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
        for entry in listing.entries {
            if entry.is_directory {
                continue;
            }
            let Some(doc_rel) = strip_documents_prefix(&entry.relative_path) else {
                continue;
            };
            let logical_rel = normalize_placeholder_relative_path(doc_rel);
            if !logical_rel.starts_with(prefix) {
                continue;
            }
            if entry.is_symlink {
                self.record_discovery_issue(&logical_rel, "symlink_in_listing");
                continue;
            }
            let Ok(key) = ObjectKey::parse(&logical_rel) else {
                // Ignore conflict-copy names (e.g. `0001 2.json`) or unrelated
                // stray files; never parse non-canonical names as valid objects.
                continue;
            };
            if key.library_id() != &self.library_id {
                continue;
            }

            if entry.is_placeholder {
                self.record_placeholder(&key);
                if matches!(key, ObjectKey::Manifest { .. }) {
                    self.record_discovery_issue(key.as_str(), "unresolved_manifest_placeholder");
                } else if matches!(key, ObjectKey::MigrationBaseline { .. }) {
                    self.record_discovery_issue(
                        key.as_str(),
                        "unresolved_migration_baseline_placeholder",
                    );
                }
                let _ = self.request_placeholder_download(&key, force_retry);
                continue;
            }

            let abs_path = self.documents_root().join(&logical_rel);
            let state = match self.backend.item_state(&abs_path) {
                Ok(s) => s,
                Err(err) => {
                    self.record_discovery_issue(
                        key.as_str(),
                        format!("item_state_failed:{}", err.category_code()),
                    );
                    continue;
                }
            };
            if state.is_symlink || !state.is_regular_file {
                self.record_discovery_issue(key.as_str(), "invalid_object_type");
                continue;
            }
            if state.has_unresolved_conflicts {
                self.record_discovery_issue(key.as_str(), "unresolved_conflict");
                continue;
            }
            if state.downloading_error.is_some() {
                self.record_discovery_issue(key.as_str(), "downloading_error");
                self.record_placeholder(&key);
                if state.download_status != DownloadAvailability::Current || state.is_downloading {
                    let _ = self.request_placeholder_download(&key, force_retry);
                }
                continue;
            }
            if state.download_status != DownloadAvailability::Current || state.is_downloading {
                // Treat BOTH `NotDownloaded` and stale `Downloaded` as
                // unresolved and request downloads even when `!is_uploaded`.
                // Unknown or stale manifests MUST also block unsafe local
                // publication until materialized and verified!
                self.record_placeholder(&key);
                if matches!(key, ObjectKey::Manifest { .. }) {
                    self.record_discovery_issue(key.as_str(), "unresolved_manifest_placeholder");
                } else if matches!(key, ObjectKey::MigrationBaseline { .. }) {
                    self.record_discovery_issue(
                        key.as_str(),
                        "unresolved_migration_baseline_placeholder",
                    );
                }
                let _ = self.request_placeholder_download(&key, force_retry);
                continue;
            }
            if !is_confirmed_current(&state) {
                // Locally staged or actively uploading — NOT remotely confirmed!
                if let Ok(mut unconf) = self.unconfirmed_objects.lock() {
                    unconf.insert(key);
                }
                continue;
            }

            match self.coordinated_hash_file_with_identity(&abs_path, state.file_identity) {
                Ok((meta, fd_id)) => {
                    self.coordinated_list_hash_reads
                        .fetch_add(1, Ordering::Relaxed);
                    self.coordinated_list_hash_bytes
                        .fetch_add(meta.byte_length, Ordering::Relaxed);
                    match self.backend.item_state(&abs_path) {
                        Ok(post_state)
                            if post_state.file_identity == Some(fd_id)
                                && is_confirmed_current(&post_state) =>
                        {
                            results.insert(key, meta);
                        }
                        _ => {
                            self.record_discovery_issue(key.as_str(), "state_changed_during_list");
                        }
                    }
                }
                Err(err) => {
                    self.record_discovery_issue(
                        key.as_str(),
                        format!("list_read_failed:{}", err.category_code()),
                    );
                    self.record_placeholder(&key);
                }
            }
        }

        if !results.is_empty() {
            self.observed_established_target
                .store(true, Ordering::Release);
            let guard_scope = format!(
                "{}__mutation_guard__",
                ObjectKey::library_prefix(&self.library_id)
            );
            if let Ok(mut map) = self.discovery_issues.lock() {
                if map
                    .get(&guard_scope)
                    .is_some_and(|r| r == "remote_library_missing")
                {
                    map.remove(&guard_scope);
                }
            }
        }

        let out: Vec<ObjectSummary> = results
            .into_iter()
            .map(|(key, meta)| ObjectSummary { key, meta })
            .collect();
        if let Ok(mut m) = self.metrics.lock() {
            m.list_entries_returned += out.len() as u64;
        }
        Ok(out)
    }

    fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
        if let Ok(mut m) = self.metrics.lock() {
            m.delete_requests += 1;
        }
        self.check_operational()
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        // Local-writer pruning may delete ONLY writer-owned manifests and
        // metadata chunks — never shared blobs, M5a migration baselines
        // (`v2/libraries/<lib>/migrations/...`), or any other shared object!
        if !matches!(key, ObjectKey::Manifest { .. } | ObjectKey::Chunk { .. }) {
            return Err(ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: "only writer-owned manifests and chunks may be deleted via local-writer pruning"
                    .to_string(),
            });
        }

        let target_path = self.resolve_safe_object_path(key)?;
        let mut deleted = false;
        self.backend
            .coordinate_write(&target_path, true, &mut |coord_path| {
                self.check_operational()?;
                self.assert_exact_coordinated_path(&target_path, coord_path)?;
                self.assert_target_and_no_visible_sibling_library(false)?;
                match fs::symlink_metadata(coord_path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(IcloudError::SymlinkRejected);
                        }
                        if !meta.is_file() {
                            return Err(IcloudError::PathAliasingRejected);
                        }
                        fs::remove_file(coord_path).map_err(|e| sanitize_io_error(&e))?;
                        deleted = true;
                        Ok(())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        deleted = false;
                        Ok(())
                    }
                    Err(e) => Err(sanitize_io_error(&e)),
                }
            })
            .map_err(|e| map_icloud_to_provider_err(key, e))?;

        if let Ok(mut staged) = self.staged_transfers.lock() {
            staged.remove(key);
        }
        self.clear_placeholder(key);
        Ok(deleted)
    }

    fn verify_complete_writer_manifest_coverage(
        &self,
        writer_prefix: &str,
        visible_confirmed_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
        accounted_staged_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
    ) -> ProviderResult<bool> {
        validate_scoped_prefix(&self.library_id, writer_prefix)?;
        if self.check_operational().is_err()
            || self
                .assert_target_and_no_visible_sibling_library(
                    self.observed_established_target.load(Ordering::Acquire),
                )
                .is_err()
        {
            return Ok(false);
        }
        let dir_path = self.documents_root().join(writer_prefix.trim_end_matches('/'));
        if self.verify_no_symlinks_from_root(&dir_path).is_err() {
            return Ok(false);
        }
        if !dir_path.exists() {
            return Ok(visible_confirmed_manifests.is_empty()
                && accounted_staged_manifests.is_empty());
        }

        let Ok(listing) = self.backend.list_tree(&self.container_root, &dir_path) else {
            return Ok(false);
        };
        // NEVER prune on an incomplete OR non-authoritative listing (e.g.
        // native macOS `read_dir` cannot prove remote completeness)!
        if !listing.listing_complete || !listing.authoritative_for_pruning {
            return Ok(false);
        }

        let mut actual_confirmed: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
        let mut actual_staged: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();

        for entry in listing.entries {
            if entry.is_directory {
                continue;
            }
            if entry.is_symlink || entry.is_placeholder {
                // Any symlink or unmaterialized placeholder under writer_prefix
                // means manifest coverage cannot be proved complete.
                return Ok(false);
            }
            let Some(doc_rel) = strip_documents_prefix(&entry.relative_path) else {
                return Ok(false);
            };
            let logical_rel = normalize_placeholder_relative_path(doc_rel);
            let Ok(key) = ObjectKey::parse(&logical_rel) else {
                // Unrecognized or conflict-copy filename under writer prefix -> unsafe!
                return Ok(false);
            };
            if !matches!(key, ObjectKey::Manifest { .. }) {
                continue;
            }
            let abs_path = self.documents_root().join(&logical_rel);
            let Ok(pre_state) = self.backend.item_state(&abs_path) else {
                return Ok(false);
            };
            if !is_materialized_current(&pre_state) {
                return Ok(false);
            }
            let Ok((meta, fd_id)) =
                self.coordinated_hash_file_with_identity(&abs_path, pre_state.file_identity)
            else {
                return Ok(false);
            };
            let Ok(post_state) = self.backend.item_state(&abs_path) else {
                return Ok(false);
            };
            if post_state.file_identity != Some(fd_id) || !is_materialized_current(&post_state) {
                return Ok(false);
            }
            if is_confirmed_current(&pre_state) && is_confirmed_current(&post_state) {
                actual_confirmed.insert(key, meta);
            } else {
                actual_staged.insert(key, meta);
            }
        }

        Ok(actual_confirmed == *visible_confirmed_manifests
            && actual_staged == *accounted_staged_manifests)
    }

    fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
        self.unresolved_placeholders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|k| k.as_str().starts_with(library_prefix))
    }

    fn has_unconfirmed_objects(&self, library_prefix: &str) -> bool {
        self.unconfirmed_objects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|k| k.as_str().starts_with(library_prefix))
    }

    fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
        let issues = self
            .discovery_issues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(reason) = issues.get("__siblings__") {
            return Some(reason.clone());
        }
        for (scope, reason) in issues.iter() {
            if scope.starts_with(library_prefix) || library_prefix.starts_with(scope.as_str()) {
                return Some(reason.clone());
            }
        }
        None
    }

    fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
        let report = self.discover_sibling_libraries_detailed().map_err(|e| {
            ProviderError::Transient {
                key: Box::new(ObjectKey::blob(
                    self.library_id.clone(),
                    Sha256Digest::from_bytes(&[]),
                )),
                reason: e.category_code().to_string(),
            }
        })?;
        Ok(report
            .siblings
            .into_iter()
            .map(|d| d.library_id)
            .collect())
    }

    fn validate_runtime_and_protection_mode(
        &self,
        protection_mode: ProtectionMode,
        runtime_mode: PublicationRuntimeMode,
    ) -> ProviderResult<()> {
        if protection_mode != ProtectionMode::ProviderManaged
            || runtime_mode != PublicationRuntimeMode::Production
        {
            return Err(ProviderError::LocalSource {
                key: Box::new(ObjectKey::blob(
                    self.library_id.clone(),
                    Sha256Digest::from_bytes(&[]),
                )),
                detail: "draft_or_simulator_runtime_rejected_by_icloud_provider".to_string(),
            });
        }
        Ok(())
    }

    fn set_external_cancellation_flag(&self, flag: Option<Arc<AtomicBool>>) {
        if let Ok(mut guard) = self.external_cancelled.lock() {
            *guard = flag;
        }
    }
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

pub(super) fn is_materialized_current(state: &UbiquitousItemState) -> bool {
    state.exists
        && !state.is_symlink
        && state.is_regular_file
        && !state.has_unresolved_conflicts
        && state.downloading_error.is_none()
        && !state.is_downloading
        && state.download_status == DownloadAvailability::Current
}

fn map_placeholder_schedule_decision(
    key: &ObjectKey,
    decision: DownloadScheduleDecision,
) -> ProviderError {
    match decision {
        DownloadScheduleDecision::DeferredLowDiskSpace => {
            map_icloud_to_provider_err(key, IcloudError::LowDiskSpace)
        }
        DownloadScheduleDecision::Cancelled => {
            map_icloud_to_provider_err(key, IcloudError::Cancelled)
        }
        DownloadScheduleDecision::Failed(kind) => {
            let icloud_err = match kind {
                IcloudTransferErrorKind::QuotaExceeded => IcloudError::QuotaExceeded,
                IcloudTransferErrorKind::Offline => IcloudError::Offline,
                IcloudTransferErrorKind::LowDiskSpace => IcloudError::LowDiskSpace,
                IcloudTransferErrorKind::PermissionDenied => IcloudError::PermissionDenied,
                IcloudTransferErrorKind::CoordinatorFailed => IcloudError::CoordinatorFailed {
                    code: "coordinator_failed".to_string(),
                },
                IcloudTransferErrorKind::Cancelled => IcloudError::Cancelled,
                IcloudTransferErrorKind::Transient => IcloudError::Io {
                    code: "download_request_failed".to_string(),
                },
            };
            map_icloud_to_provider_err(key, icloud_err)
        }
        DownloadScheduleDecision::Requested
        | DownloadScheduleDecision::AlreadyInFlight
        | DownloadScheduleDecision::DeferredConcurrencyLimit
        | DownloadScheduleDecision::DeferredBackoff => ProviderError::Transient {
            key: Box::new(key.clone()),
            reason: format!("placeholder_pending: {decision:?}"),
        },
    }
}

pub(super) fn is_confirmed_current(state: &UbiquitousItemState) -> bool {
    is_materialized_current(state)
        && state.is_uploaded
        && !state.is_uploading
        && state.uploading_error.is_none()
}

fn reject_draft_mode_in_icloud_payload(key: &ObjectKey, bytes: &[u8]) -> ProviderResult<()> {
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) {
        if val.get("protection_mode").and_then(|v| v.as_str())
            == Some(PROTECTION_MODE_UNENCRYPTED_TEST_DRAFT)
        {
            return Err(ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: "draft_protection_mode_rejected_in_icloud_provider".to_string(),
            });
        }
    }
    Ok(())
}

fn reject_non_provider_managed_baseline_in_icloud(
    key: &ObjectKey,
    bytes: &[u8],
) -> ProviderResult<()> {
    let valid = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|val| {
            val.get("protection_mode")
                .and_then(|v| v.as_str())
                .map(|m| m == PROTECTION_MODE_PROVIDER_MANAGED)
        })
        .unwrap_or(false);
    if !valid {
        return Err(ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: "unsupported_protection_mode_in_icloud_provider".to_string(),
        });
    }
    Ok(())
}

pub(super) fn open_regular_file_nofollow(path: &Path) -> Result<(File, FileIdentity), IcloudError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    {
        let sm = fs::symlink_metadata(path).map_err(|e| sanitize_io_error(&e))?;
        if sm.file_type().is_symlink() {
            return Err(IcloudError::SymlinkRejected);
        }
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return IcloudError::SymlinkRejected;
        }
        sanitize_io_error(&e)
    })?;
    let meta = file.metadata().map_err(|e| sanitize_io_error(&e))?;
    if meta.file_type().is_symlink() {
        return Err(IcloudError::SymlinkRejected);
    }
    if !meta.is_file() {
        return Err(IcloudError::PathAliasingRejected);
    }
    Ok((file, file_identity_from_metadata(&meta)))
}

#[cfg(target_os = "macos")]
enum ExclusiveRenameOutcome {
    Created,
    AlreadyExists,
}

#[cfg(target_os = "macos")]
fn macos_rename_exclusive(src: &Path, dst: &Path) -> Result<ExclusiveRenameOutcome, IcloudError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    const RENAME_EXCL: libc::c_uint = 0x0000_0004;
    extern "C" {
        fn renamex_np(
            from: *const libc::c_char,
            to: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
    }
    let src_c =
        CString::new(src.as_os_str().as_bytes()).map_err(|_| IcloudError::PathAliasingRejected)?;
    let dst_c =
        CString::new(dst.as_os_str().as_bytes()).map_err(|_| IcloudError::PathAliasingRejected)?;
    let rc = unsafe { renamex_np(src_c.as_ptr(), dst_c.as_ptr(), RENAME_EXCL) };
    if rc == 0 {
        return Ok(ExclusiveRenameOutcome::Created);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EEXIST) {
        return Ok(ExclusiveRenameOutcome::AlreadyExists);
    }
    Err(IcloudError::Io {
        code: "atomic_exclusive_placement_failed".to_string(),
    })
}

/// Map a portable `ObjectKey` (`v2/libraries/<library-id>/...`) to its
/// container-relative path (`Documents/v2/libraries/<library-id>/...`).
pub(crate) fn container_relative_key(key: &ObjectKey) -> String {
    format!("{ICLOUD_DOCUMENTS_SUBDIR}/{}", key.as_str())
}

/// Strip the leading `Documents/` prefix from a container-relative path.
pub(crate) fn strip_documents_prefix(container_rel: &str) -> Option<&str> {
    container_rel.strip_prefix("Documents/")
}

/// Given `/path/to/foo.json`, return `/path/to/.foo.json.icloud`.
pub(crate) fn icloud_placeholder_path(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with('.') && name.ends_with(".icloud") {
        return Some(path.to_path_buf());
    }
    let parent = path.parent()?;
    Some(parent.join(format!(".{name}.icloud")))
}

/// Convert `v2/libraries/lib/writers/.../.00000000000000000001.json.icloud` back
/// into its canonical logical path `v2/libraries/lib/writers/.../00000000000000000001.json`.
pub(crate) fn normalize_placeholder_relative_path(rel: &str) -> String {
    let Some((dir, file)) = rel.rsplit_once('/') else {
        return strip_icloud_placeholder_name(rel).to_string();
    };
    let clean = strip_icloud_placeholder_name(file);
    format!("{dir}/{clean}")
}

pub(crate) fn strip_icloud_placeholder_name(name: &str) -> &str {
    name.strip_prefix('.')
        .and_then(|s| s.strip_suffix(".icloud"))
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}

pub(crate) fn is_icloud_placeholder_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".icloud") && name.len() > ".icloud".len() + 1
}

pub(super) fn validate_scoped_prefix(bound_library: &LibraryId, prefix: &str) -> ProviderResult<()> {
    if prefix.is_empty()
        || !prefix.is_ascii()
        || prefix.starts_with('/')
        || prefix.contains('\\')
        || prefix.contains("//")
        || prefix.split('/').any(|seg| seg == "." || seg == "..")
    {
        return Err(ProviderError::InvalidPrefix {
            prefix: prefix.to_string(),
        });
    }
    let expected_prefix = ObjectKey::library_prefix(bound_library);
    if !prefix.starts_with(&expected_prefix) {
        return Err(ProviderError::InvalidPrefix {
            prefix: prefix.to_string(),
        });
    }
    Ok(())
}

pub(super) fn map_icloud_to_provider_err(key: &ObjectKey, err: IcloudError) -> ProviderError {
    match err {
        IcloudError::SymlinkRejected
        | IcloudError::PathAliasingRejected
        | IcloudError::InvalidKey { .. } => ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: err.category_code().to_string(),
        },
        IcloudError::Io { code } => ProviderError::Transient {
            key: Box::new(key.clone()),
            reason: format!("io_error:{code}"),
        },
        other => ProviderError::Transient {
            key: Box::new(key.clone()),
            reason: other.category_code().to_string(),
        },
    }
}

pub(super) fn finalize_sha256(hasher: Sha256) -> Sha256Digest {
    let raw = hasher.finalize();
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Sha256Digest::parse_canonical(&hex).expect("valid sha256 output")
}

pub(super) fn stream_hash_open_file(f: &mut File) -> Result<ObjectMeta, IcloudError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| sanitize_io_error(&e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok(ObjectMeta {
        byte_length: total,
        digest: finalize_sha256(hasher),
    })
}

fn stream_copy_and_verify(
    src: &Path,
    dst: &Path,
    expected: &ObjectMeta,
) -> Result<(), IcloudError> {
    let (mut input, _id) = open_regular_file_nofollow(src)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| sanitize_io_error(&e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut total = 0u64;
    loop {
        let n = input.read(&mut buf).map_err(|e| sanitize_io_error(&e))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|e| sanitize_io_error(&e))?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    output.sync_all().map_err(|e| sanitize_io_error(&e))?;
    let digest = finalize_sha256(hasher);
    if total != expected.byte_length || digest != expected.digest {
        return Err(IcloudError::Io {
            code: "staged_source_digest_mismatch".to_string(),
        });
    }
    Ok(())
}

/// Platform-aware helper returning the macOS iCloud backend on macOS or
/// `IcloudError::UnsupportedPlatform` on Windows / Linux (zero Apple deps!).
#[cfg(target_os = "macos")]
pub fn create_platform_icloud_backend() -> Result<Arc<native_macos::MacOsIcloudBackend>, IcloudError>
{
    Ok(Arc::new(native_macos::MacOsIcloudBackend::new()))
}

#[cfg(not(target_os = "macos"))]
pub fn create_platform_icloud_backend() -> Result<(), IcloudError> {
    Err(IcloudError::UnsupportedPlatform)
}

pub fn icloud_container_id() -> &'static str {
    ICLOUD_CONTAINER_ID
}
