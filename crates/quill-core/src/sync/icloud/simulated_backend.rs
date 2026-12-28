//! Injected local filesystem + system-state backend for `IcloudProvider`
//! (#370 M4b).
//!
//! Exercises the exact same `IcloudProvider<B>` code paths locally over a
//! disposable container directory without calling any real Apple ubiquity API,
//! live account, or production path.
//!
//! Supports independent per-device views over one shared isolated container:
//! - separate local staging vs cloud upload confirmation (`is_uploaded`),
//! - upload failure injection (quota exceeded, offline, low disk space, transient),
//! - independent download availability per device (evicted, delayed, `.icloud`
//!   placeholder materialization, download errors),
//! - unresolved conflict flags,
//! - coordinator read/write failure injection,
//! - incomplete/partial/omitted listings,
//! - low disk space simulation,
//! - opaque account tokens with non-byte-identical archives that still compare
//!   equal via `token_equals` (`isEqual:`), plus sign-out/switch and active
//!   observer notification firing.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::sync::format::ObjectKey;

use super::{
    container_relative_key, file_identity_from_metadata, icloud_placeholder_path,
    is_icloud_placeholder_name, normalize_placeholder_relative_path, DownloadAvailability,
    IcloudConsent, IcloudError, IcloudObserverHandle, IcloudSystemBackend,
    IcloudTransferErrorKind, ListedContainerEntry, ListingResult, OpaqueAccountToken,
    UbiquitousItemState, ICLOUD_DOCUMENTS_SUBDIR,
};

/// Injected opaque account token whose `archive_bytes` includes an instance
/// `archive_nonce` so two equal tokens (`logical_id == logical_id`) produce
/// DIFFERENT archived byte blobs — proving callers compare via `token_equals`
/// (`isEqual:`) rather than archived byte equality.
#[derive(Clone)]
pub struct SimulatedAccountToken {
    logical_id: String,
    archive_nonce: u64,
}

impl SimulatedAccountToken {
    pub fn new(logical_id: impl Into<String>, archive_nonce: u64) -> Self {
        Self {
            logical_id: logical_id.into(),
            archive_nonce,
        }
    }

    pub fn logical_id(&self) -> &str {
        &self.logical_id
    }
}

impl fmt::Debug for SimulatedAccountToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SimulatedAccountToken(<redacted>)")
    }
}

impl OpaqueAccountToken for SimulatedAccountToken {
    fn token_equals(&self, other: &dyn OpaqueAccountToken) -> bool {
        other
            .as_any()
            .downcast_ref::<SimulatedAccountToken>()
            .is_some_and(|o| o.logical_id == self.logical_id)
    }

    fn archive_bytes(&self) -> Result<Vec<u8>, IcloudError> {
        Ok(format!("sim-token:{}:{}", self.logical_id, self.archive_nonce).into_bytes())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Default)]
struct SharedCloudState {
    /// Relative paths (`v2/libraries/...`) confirmed uploaded in the simulated cloud.
    uploaded_paths: BTreeSet<String>,
    /// Relative paths currently in `uploading` state.
    uploading_paths: BTreeSet<String>,
    /// Per-path uploading error injected for upload observation.
    uploading_errors: BTreeMap<String, (IcloudTransferErrorKind, String)>,
    /// Per-path unresolved conflict marker.
    conflicted_paths: BTreeSet<String>,
}

struct RegisteredObserver {
    active: Arc<AtomicBool>,
    on_account_change: Arc<dyn Fn() + Send + Sync>,
    on_remote_change: Arc<dyn Fn() + Send + Sync>,
}

pub type CoordHook = Arc<dyn Fn(&Path) -> Option<PathBuf> + Send + Sync>;
pub type ObserverStopHook = Arc<dyn Fn(Duration) -> bool + Send + Sync>;
pub type ObserverStartHook = Arc<dyn Fn() + Send + Sync>;

struct DeviceInjectedState {
    account_token: Option<Arc<dyn OpaqueAccountToken>>,
    /// Optional injected error returned by `current_account_token()`.
    account_token_error: Option<IcloudError>,
    /// Optional hook invoked during `current_account_token()` (outside lock).
    account_token_hook: Option<ObserverStartHook>,
    /// Relative paths evicted/placeholder on THIS device specifically.
    evicted_paths: BTreeSet<String>,
    /// Relative paths with stale local copy (`DownloadAvailability::Downloaded`).
    stale_downloaded_paths: BTreeSet<String>,
    /// Relative paths where `start_downloading` has been called and is still in progress.
    downloading_paths: BTreeSet<String>,
    /// Relative paths that auto-materialize immediately when `start_downloading` is called.
    auto_materialize_on_download: bool,
    /// Per-path download error returned when inspecting or requesting download.
    downloading_errors: BTreeMap<String, (IcloudTransferErrorKind, String)>,
    /// Per-path `item_state` errors injected for fault testing.
    item_state_errors: BTreeMap<String, IcloudError>,
    /// Relative paths omitted from `list_tree` on this device (partial listing).
    omitted_from_list: BTreeSet<String>,
    /// Whether initial metadata gathering has completed (mirrors macOS `NSMetadataQuery`).
    metadata_gathering_finished: bool,
    /// Mirror `MacOsIcloudBackend::resolve_container_root` resetting gathering
    /// readiness on every resolution until `ensure_metadata_gathered` completes.
    reset_gathering_on_resolve: bool,
    /// Mirror `MacOsIcloudBackend` requiring container resolution before
    /// `current_account_token()` can read the ubiquitous token on a cold start.
    require_resolve_before_token: bool,
    resolved_once: bool,
    /// Optional injected error returned by `ensure_metadata_gathered`.
    gathering_error: Option<IcloudError>,
    /// Count of `ensure_metadata_gathered` invocations.
    gathering_calls: usize,
    /// Whether `list_tree` reports `listing_complete = true`.
    listing_complete: bool,
    /// Whether `list_tree` reports `authoritative_for_pruning = true`.
    authoritative_for_pruning: bool,
    /// Injected `list_tree` failures (FIFO queue).
    next_list_tree_failures: VecDeque<IcloudError>,
    /// Injected coordinator read failures (FIFO queue).
    next_coord_read_failures: VecDeque<IcloudError>,
    /// Injected coordinator write failures (FIFO queue).
    next_coord_write_failures: VecDeque<IcloudError>,
    /// Optional hook invoked during `coordinate_read` (can mutate files, block
    /// on barriers, or return a redirected path to test path-aliasing rejection).
    coord_read_hook: Option<CoordHook>,
    /// Optional hook invoked during `coordinate_write` (can block on barriers or
    /// return a redirected path to test path-aliasing rejection).
    coord_write_hook: Option<CoordHook>,
    /// Optional hook invoked during `start_observers` (e.g. barrier to test
    /// bounded shutdown while `attach` is blocked in observer startup).
    observer_start_hook: Option<ObserverStartHook>,
    /// Optional hook invoked during `SimulatedObserverHandle::stop_bounded`.
    observer_stop_hook: Option<ObserverStopHook>,
    /// Injected `start_downloading` call log (relative paths).
    download_requests: Vec<String>,
    /// Injected available disk bytes (`None` means unlimited/unbounded).
    available_disk_bytes: Option<u64>,
    /// Allow resolving container root even when `is_dev == false` in unbundled test hosts.
    resolve_error: Option<IcloudError>,
    /// Enforce dev refusal (`is_dev == true` always fails with `RefusedInDev`).
    enforce_dev_guard: bool,
    /// Active observer registrations on this device.
    observers: Vec<RegisteredObserver>,
}

impl Default for DeviceInjectedState {
    fn default() -> Self {
        Self {
            account_token: None,
            account_token_error: None,
            account_token_hook: None,
            evicted_paths: BTreeSet::new(),
            stale_downloaded_paths: BTreeSet::new(),
            downloading_paths: BTreeSet::new(),
            auto_materialize_on_download: false,
            downloading_errors: BTreeMap::new(),
            item_state_errors: BTreeMap::new(),
            omitted_from_list: BTreeSet::new(),
            metadata_gathering_finished: true,
            reset_gathering_on_resolve: false,
            require_resolve_before_token: false,
            resolved_once: false,
            gathering_error: None,
            gathering_calls: 0,
            listing_complete: true,
            authoritative_for_pruning: true,
            next_list_tree_failures: VecDeque::new(),
            next_coord_read_failures: VecDeque::new(),
            next_coord_write_failures: VecDeque::new(),
            coord_read_hook: None,
            coord_write_hook: None,
            observer_start_hook: None,
            observer_stop_hook: None,
            download_requests: Vec::new(),
            available_disk_bytes: Some(10 * 1024 * 1024 * 1024),
            resolve_error: None,
            enforce_dev_guard: true,
            observers: Vec::new(),
        }
    }
}

/// Shared simulated iCloud container backing one or more independent
/// `InjectedIcloudBackend` device views over a single disposable directory.
pub struct SharedSimulatedIcloudContainer {
    container_root: PathBuf,
    cloud: Arc<Mutex<SharedCloudState>>,
}

impl SharedSimulatedIcloudContainer {
    pub fn new(container_root: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&container_root)?;
        Ok(Self {
            container_root,
            cloud: Arc::new(Mutex::new(SharedCloudState::default())),
        })
    }

    pub fn container_root(&self) -> &Path {
        &self.container_root
    }

    /// Create an independent device backend view attached to this container.
    pub fn device_backend(
        &self,
        initial_account: Option<SimulatedAccountToken>,
    ) -> Arc<InjectedIcloudBackend> {
        let dev = DeviceInjectedState {
            account_token: initial_account
                .map(|t| Arc::new(t) as Arc<dyn OpaqueAccountToken>),
            ..Default::default()
        };
        Arc::new(InjectedIcloudBackend {
            container_root: self.container_root.clone(),
            cloud: Arc::clone(&self.cloud),
            device: Mutex::new(dev),
        })
    }

    /// Mark one staged object key as remotely confirmed uploaded in iCloud.
    pub fn confirm_upload(&self, key: &ObjectKey) {
        let rel = container_relative_key(key);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        cloud.uploading_paths.remove(&rel);
        cloud.uploading_errors.remove(&rel);
        cloud.uploaded_paths.insert(rel);
    }

    /// Confirm all currently staged files existing under
    /// `Documents/v2/libraries/` on disk that do not have an active upload
    /// error or unresolved conflict. Never touches legacy `Documents/` files
    /// outside `Documents/v2/libraries/`.
    pub fn confirm_all_staged_uploads(&self) -> usize {
        let v2_dir = self
            .container_root
            .join(ICLOUD_DOCUMENTS_SUBDIR)
            .join("v2")
            .join("libraries");
        if !v2_dir.exists() {
            return 0;
        }
        let mut files = Vec::new();
        collect_regular_files(&self.container_root, &v2_dir, &mut files);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        let mut confirmed = 0usize;
        for rel in files {
            if cloud.uploading_errors.contains_key(&rel) || cloud.conflicted_paths.contains(&rel) {
                continue;
            }
            if cloud.uploaded_paths.insert(rel.clone()) {
                cloud.uploading_paths.remove(&rel);
                confirmed += 1;
            }
        }
        confirmed
    }

    pub fn set_uploading(&self, key: &ObjectKey, uploading: bool) {
        let rel = container_relative_key(key);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        if uploading {
            cloud.uploading_paths.insert(rel);
        } else {
            cloud.uploading_paths.remove(&rel);
        }
    }

    pub fn set_upload_error(
        &self,
        key: &ObjectKey,
        kind: IcloudTransferErrorKind,
        detail: impl Into<String>,
    ) {
        let rel = container_relative_key(key);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        cloud.uploaded_paths.remove(&rel);
        cloud.uploading_paths.remove(&rel);
        cloud.uploading_errors.insert(rel, (kind, detail.into()));
    }

    pub fn clear_upload_error(&self, key: &ObjectKey) {
        let rel = container_relative_key(key);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        cloud.uploading_errors.remove(&rel);
    }

    pub fn set_unresolved_conflict(&self, key: &ObjectKey, conflicted: bool) {
        let rel = container_relative_key(key);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        if conflicted {
            cloud.conflicted_paths.insert(rel);
        } else {
            cloud.conflicted_paths.remove(&rel);
        }
    }

    pub fn is_uploaded(&self, key: &ObjectKey) -> bool {
        self.cloud
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .uploaded_paths
            .contains(&container_relative_key(key))
    }
}

/// Per-device injected `IcloudSystemBackend` operating over a real disposable
/// directory with controllable upload, eviction, conflict, coordinator, quota,
/// listing, disk-space, and account-identity states.
pub struct InjectedIcloudBackend {
    container_root: PathBuf,
    cloud: Arc<Mutex<SharedCloudState>>,
    device: Mutex<DeviceInjectedState>,
}

struct SimulatedObserverHandle {
    active: Arc<AtomicBool>,
    stop_hook: Option<ObserverStopHook>,
}

impl IcloudObserverHandle for SimulatedObserverHandle {
    fn stop(&self) {
        self.active.store(false, Ordering::Release);
    }

    fn stop_bounded(&self, timeout: Duration) -> bool {
        self.active.store(false, Ordering::Release);
        if let Some(ref hook) = self.stop_hook {
            return hook(timeout);
        }
        true
    }
}

impl Drop for SimulatedObserverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl InjectedIcloudBackend {
    pub fn container_root(&self) -> &Path {
        &self.container_root
    }

    pub fn set_account(&self, token: Option<SimulatedAccountToken>) {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.account_token = token.map(|t| Arc::new(t) as Arc<dyn OpaqueAccountToken>);
    }

    pub fn set_account_token_error(&self, err: Option<IcloudError>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .account_token_error = err;
    }

    pub fn set_account_token_hook(&self, hook: Option<ObserverStartHook>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .account_token_hook = hook;
    }

    pub fn set_metadata_gathering_finished(&self, finished: bool) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metadata_gathering_finished = finished;
    }

    pub fn set_reset_gathering_on_resolve(&self, reset: bool) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_gathering_on_resolve = reset;
    }

    pub fn set_require_resolve_before_token(&self, require: bool) {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.require_resolve_before_token = require;
        if require {
            dev.resolved_once = false;
        }
    }

    pub fn set_gathering_error(&self, err: Option<IcloudError>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gathering_error = err;
    }

    pub fn gathering_calls(&self) -> usize {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gathering_calls
    }

    pub fn fail_next_list_tree(&self, err: IcloudError) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_list_tree_failures
            .push_back(err);
    }

    pub fn set_observer_start_hook(&self, hook: Option<ObserverStartHook>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observer_start_hook = hook;
    }

    pub fn fire_account_change(&self) {
        let callbacks: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
            dev.observers.retain(|o| o.active.load(Ordering::Acquire));
            dev.observers
                .iter()
                .map(|o| Arc::clone(&o.on_account_change))
                .collect()
        };
        for cb in callbacks {
            cb();
        }
    }

    pub fn fire_remote_change(&self) {
        let callbacks: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
            dev.observers.retain(|o| o.active.load(Ordering::Acquire));
            dev.observers
                .iter()
                .map(|o| Arc::clone(&o.on_remote_change))
                .collect()
        };
        for cb in callbacks {
            cb();
        }
    }

    pub fn active_observer_count(&self) -> usize {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.observers.retain(|o| o.active.load(Ordering::Acquire));
        dev.observers.len()
    }

    /// Mark `key` evicted/placeholder on this device (file bytes stay on disk
    /// in the shared container for other devices while THIS device sees
    /// `DownloadAvailability::NotDownloaded` until `materialize_download`!).
    pub fn mark_evicted(&self, key: &ObjectKey) {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.evicted_paths.insert(container_relative_key(key));
    }

    pub fn set_evicted_rel_path(&self, container_rel_path: &str, evicted: bool) {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        if evicted {
            dev.evicted_paths.insert(container_rel_path.to_string());
        } else {
            dev.evicted_paths.remove(container_rel_path);
            dev.downloading_paths.remove(container_rel_path);
            dev.downloading_errors.remove(container_rel_path);
        }
    }

    /// Mark `key` as a stale local copy (`DownloadAvailability::Downloaded` —
    /// newer version exists remotely, NOT `Current`).
    pub fn mark_stale_downloaded(&self, key: &ObjectKey) {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.stale_downloaded_paths
            .insert(container_relative_key(key));
    }

    /// Materialize a previously evicted/placeholder or stale object on this device.
    pub fn materialize_download(&self, key: &ObjectKey) {
        let rel = container_relative_key(key);
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.evicted_paths.remove(&rel);
        dev.stale_downloaded_paths.remove(&rel);
        dev.downloading_paths.remove(&rel);
        dev.downloading_errors.remove(&rel);
    }

    pub fn set_item_state_error(&self, key: &ObjectKey, err: IcloudError) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .item_state_errors
            .insert(container_relative_key(key), err);
    }

    pub fn clear_item_state_error(&self, key: &ObjectKey) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .item_state_errors
            .remove(&container_relative_key(key));
    }

    pub fn set_authoritative_for_pruning(&self, authoritative: bool) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .authoritative_for_pruning = authoritative;
    }

    pub fn set_coord_read_hook(&self, hook: Option<CoordHook>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .coord_read_hook = hook;
    }

    pub fn set_coord_write_hook(&self, hook: Option<CoordHook>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .coord_write_hook = hook;
    }

    pub fn set_observer_stop_hook(&self, hook: Option<ObserverStopHook>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observer_stop_hook = hook;
    }

    pub fn unconfirm_upload(&self, key: &ObjectKey) {
        let rel = container_relative_key(key);
        let mut cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        cloud.uploaded_paths.remove(&rel);
    }

    pub fn set_auto_materialize_on_download(&self, auto: bool) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_materialize_on_download = auto;
    }

    pub fn set_download_error(
        &self,
        key: &ObjectKey,
        kind: IcloudTransferErrorKind,
        detail: impl Into<String>,
    ) {
        let rel = container_relative_key(key);
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.downloading_paths.remove(&rel);
        dev.downloading_errors.insert(rel, (kind, detail.into()));
    }

    pub fn clear_download_error(&self, key: &ObjectKey) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .downloading_errors
            .remove(&container_relative_key(key));
    }

    pub fn download_requests(&self) -> Vec<String> {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .download_requests
            .clone()
    }

    pub fn clear_download_requests(&self) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .download_requests
            .clear();
    }

    pub fn set_listing_complete(&self, complete: bool) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .listing_complete = complete;
    }

    pub fn omit_from_listing(&self, key: &ObjectKey) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .omitted_from_list
            .insert(container_relative_key(key));
    }

    pub fn restore_to_listing(&self, key: &ObjectKey) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .omitted_from_list
            .remove(&container_relative_key(key));
    }

    pub fn fail_next_coordinator_read(&self, err: IcloudError) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_coord_read_failures
            .push_back(err);
    }

    pub fn fail_next_coordinator_write(&self, err: IcloudError) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_coord_write_failures
            .push_back(err);
    }

    pub fn set_available_disk_bytes(&self, bytes: Option<u64>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available_disk_bytes = bytes;
    }

    pub fn set_resolve_error(&self, err: Option<IcloudError>) {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resolve_error = err;
    }

    fn relative_key(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.container_root).ok()?;
        let joined = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        Some(normalize_placeholder_relative_path(&joined))
    }
}

impl IcloudSystemBackend for InjectedIcloudBackend {
    fn resolve_container_root(
        &self,
        is_dev: bool,
        consent: &IcloudConsent,
        _timeout: Duration,
    ) -> Result<PathBuf, IcloudError> {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        if dev.enforce_dev_guard && is_dev {
            return Err(IcloudError::RefusedInDev);
        }
        if !consent.is_read_only() && !consent.has_provider_managed_disclosure() {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        if let Some(ref err) = dev.resolve_error {
            return Err(err.clone());
        }
        if dev.reset_gathering_on_resolve {
            dev.metadata_gathering_finished = false;
        }
        dev.resolved_once = true;
        Ok(self.container_root.clone())
    }

    fn current_account_token(&self) -> Result<Option<Arc<dyn OpaqueAccountToken>>, IcloudError> {
        let hook = self
            .device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .account_token_hook
            .clone();
        if let Some(h) = hook {
            h();
        }
        let dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        if dev.require_resolve_before_token && !dev.resolved_once {
            return Err(IcloudError::ConsentRequired);
        }
        if let Some(ref err) = dev.account_token_error {
            return Err(err.clone());
        }
        Ok(dev.account_token.clone())
    }

    fn unarchive_account_token(
        &self,
        archived_bytes: &[u8],
    ) -> Result<Arc<dyn OpaqueAccountToken>, IcloudError> {
        let raw = std::str::from_utf8(archived_bytes).map_err(|_| IcloudError::TokenArchiveError {
            code: "invalid_utf8_archive".to_string(),
        })?;
        let rest = raw
            .strip_prefix("sim-token:")
            .ok_or_else(|| IcloudError::TokenArchiveError {
                code: "bad_archive_prefix".to_string(),
            })?;
        let (logical_id, nonce_str) =
            rest.rsplit_once(':')
                .ok_or_else(|| IcloudError::TokenArchiveError {
                    code: "bad_archive_format".to_string(),
                })?;
        let nonce: u64 = nonce_str
            .parse()
            .map_err(|_| IcloudError::TokenArchiveError {
                code: "bad_archive_nonce".to_string(),
            })?;
        Ok(Arc::new(SimulatedAccountToken::new(logical_id, nonce)))
    }

    fn item_state(&self, path: &Path) -> Result<UbiquitousItemState, IcloudError> {
        let Some(rel) = self.relative_key(path) else {
            return Ok(UbiquitousItemState::missing());
        };

        {
            let dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = dev.item_state_errors.get(&rel) {
                return Err(err.clone());
            }
        }

        let (
            exists,
            is_regular_file,
            is_directory,
            is_symlink,
            file_size,
            file_identity,
            on_disk_placeholder,
        ) = match fs::symlink_metadata(path) {
            Ok(meta) => {
                let sym = meta.file_type().is_symlink();
                let is_file = !sym && meta.is_file();
                (
                    true,
                    is_file,
                    !sym && meta.is_dir(),
                    sym,
                    Some(meta.len()),
                    is_file.then(|| file_identity_from_metadata(&meta)),
                    false,
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(ph) = icloud_placeholder_path(path).filter(|p| p.exists()) {
                    let ph_meta = fs::symlink_metadata(&ph).ok();
                    let sym = ph_meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
                    (true, false, false, sym, ph_meta.map(|m| m.len()), None, true)
                } else {
                    return Ok(UbiquitousItemState::missing());
                }
            }
            Err(e) => return Err(super::sanitize_io_error(&e)),
        };

        if is_symlink {
            let mut s = UbiquitousItemState::missing();
            s.exists = true;
            s.is_symlink = true;
            return Ok(s);
        }

        let cloud = self.cloud.lock().unwrap_or_else(|e| e.into_inner());
        let dev = self.device.lock().unwrap_or_else(|e| e.into_inner());

        let is_uploaded = cloud.uploaded_paths.contains(&rel);
        let is_uploading = cloud.uploading_paths.contains(&rel);
        let uploading_error = cloud.uploading_errors.get(&rel).cloned();
        let has_unresolved_conflicts = cloud.conflicted_paths.contains(&rel);

        let is_evicted = on_disk_placeholder || dev.evicted_paths.contains(&rel);
        let is_stale_downloaded = !is_evicted && dev.stale_downloaded_paths.contains(&rel);
        let is_downloading = dev.downloading_paths.contains(&rel);
        let downloading_error = dev.downloading_errors.get(&rel).cloned();
        let download_status = if is_evicted {
            DownloadAvailability::NotDownloaded
        } else if is_stale_downloaded {
            DownloadAvailability::Downloaded
        } else {
            DownloadAvailability::Current
        };

        Ok(UbiquitousItemState {
            exists,
            is_regular_file,
            is_directory,
            is_symlink: false,
            is_uploaded,
            is_uploading,
            uploading_error,
            download_status,
            is_downloading,
            downloading_error,
            has_unresolved_conflicts,
            file_size,
            file_identity,
        })
    }

    fn start_downloading(&self, path: &Path) -> Result<(), IcloudError> {
        let Some(rel) = self.relative_key(path) else {
            return Err(IcloudError::PathAliasingRejected);
        };
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.download_requests.push(rel.clone());
        if let Some((kind, _)) = dev.downloading_errors.get(&rel).map(|(k, d)| (*k, d.clone())) {
            return Err(match kind {
                IcloudTransferErrorKind::QuotaExceeded => IcloudError::QuotaExceeded,
                IcloudTransferErrorKind::Offline => IcloudError::Offline,
                IcloudTransferErrorKind::LowDiskSpace => IcloudError::LowDiskSpace,
                IcloudTransferErrorKind::PermissionDenied => IcloudError::PermissionDenied,
                IcloudTransferErrorKind::Cancelled => IcloudError::Cancelled,
                _ => IcloudError::Io {
                    code: kind.as_str().to_string(),
                },
            });
        }
        if dev.auto_materialize_on_download {
            dev.evicted_paths.remove(&rel);
            dev.stale_downloaded_paths.remove(&rel);
            dev.downloading_paths.remove(&rel);
        } else {
            dev.downloading_paths.insert(rel);
        }
        Ok(())
    }

    fn coordinate_read(
        &self,
        path: &Path,
        _without_changes: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        let (injected_err, hook) = {
            let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
            (
                dev.next_coord_read_failures.pop_front(),
                dev.coord_read_hook.clone(),
            )
        };
        if let Some(err) = injected_err {
            return Err(err);
        }
        let effective = hook.and_then(|h| h(path));
        accessor(effective.as_deref().unwrap_or(path))
    }

    fn coordinate_write(
        &self,
        path: &Path,
        _for_deleting: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        let (injected_err, hook) = {
            let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
            (
                dev.next_coord_write_failures.pop_front(),
                dev.coord_write_hook.clone(),
            )
        };
        if let Some(err) = injected_err {
            return Err(err);
        }
        let effective = hook.and_then(|h| h(path));
        accessor(effective.as_deref().unwrap_or(path))
    }

    fn list_tree(
        &self,
        container_root: &Path,
        dir_path: &Path,
    ) -> Result<ListingResult, IcloudError> {
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = dev.next_list_tree_failures.pop_front() {
            return Err(err);
        }
        let mut entries = Vec::new();
        let mut had_error = false;
        walk_injected_tree(
            container_root,
            dir_path,
            &dev.evicted_paths,
            &dev.omitted_from_list,
            &mut entries,
            &mut had_error,
        );
        let listing_complete = dev.metadata_gathering_finished
            && dev.listing_complete
            && dev.omitted_from_list.is_empty()
            && !had_error;
        let authoritative_for_pruning = listing_complete && dev.authoritative_for_pruning;
        Ok(ListingResult {
            entries,
            listing_complete,
            authoritative_for_pruning,
        })
    }

    fn available_disk_bytes(&self, _path: &Path) -> Result<Option<u64>, IcloudError> {
        Ok(self
            .device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available_disk_bytes)
    }

    fn start_observers(
        &self,
        _container_root: &Path,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
        let start_hook = {
            let dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
            dev.observer_start_hook.clone()
        };
        if let Some(hook) = start_hook {
            hook();
        }
        let active = Arc::new(AtomicBool::new(true));
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        let stop_hook = dev.observer_stop_hook.clone();
        dev.observers.push(RegisteredObserver {
            active: Arc::clone(&active),
            on_account_change,
            on_remote_change,
        });
        Ok(Box::new(SimulatedObserverHandle { active, stop_hook }))
    }

    fn ensure_metadata_gathered(
        &self,
        _container_root: &Path,
        cancel: &AtomicBool,
        _timeout: Duration,
    ) -> Result<(), IcloudError> {
        if cancel.load(Ordering::Acquire) {
            return Err(IcloudError::Cancelled);
        }
        let mut dev = self.device.lock().unwrap_or_else(|e| e.into_inner());
        dev.gathering_calls += 1;
        if let Some(ref err) = dev.gathering_error {
            return Err(err.clone());
        }
        if dev.reset_gathering_on_resolve {
            dev.metadata_gathering_finished = true;
        }
        Ok(())
    }
}

fn collect_regular_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_regular_files(root, &path, out);
        } else if meta.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel
                    .components()
                    .filter_map(|c| c.as_os_str().to_str())
                    .collect::<Vec<_>>()
                    .join("/");
                if !is_icloud_placeholder_name(&entry.file_name().to_string_lossy()) {
                    out.push(rel_str);
                }
            }
        }
    }
}

fn walk_injected_tree(
    container_root: &Path,
    dir_path: &Path,
    evicted_paths: &BTreeSet<String>,
    omitted_from_list: &BTreeSet<String>,
    out: &mut Vec<ListedContainerEntry>,
    had_error: &mut bool,
) {
    let read_dir = match fs::read_dir(dir_path) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            *had_error = true;
            return;
        }
    };
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            *had_error = true;
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            *had_error = true;
            continue;
        };
        let Ok(rel) = path.strip_prefix(container_root) else {
            *had_error = true;
            continue;
        };
        let rel_str = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        let logical = normalize_placeholder_relative_path(&rel_str);
        if omitted_from_list.contains(&logical) {
            continue;
        }
        let is_symlink = meta.file_type().is_symlink();
        let is_directory = !is_symlink && meta.is_dir();
        let name_str = entry.file_name();
        let is_placeholder = !is_directory
            && !is_symlink
            && (is_icloud_placeholder_name(&name_str.to_string_lossy())
                || evicted_paths.contains(&logical));
        out.push(ListedContainerEntry {
            relative_path: rel_str,
            is_directory,
            is_symlink,
            is_placeholder,
        });
        if is_directory {
            walk_injected_tree(
                container_root,
                &path,
                evicted_paths,
                omitted_from_list,
                out,
                had_error,
            );
        }
    }
}
