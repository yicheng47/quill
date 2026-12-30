//! Strictly read-only iCloud container inspection, read-only v2 preview
//! provider, and native coordinated legacy source (#370 M5b).
//!
//! Safety invariants:
//! - Never synthesizes upload consent (`IcloudConsent::for_provider_managed_sync`),
//!   never binds `sync_destinations`, never creates directories inside the
//!   ubiquity container, and fails closed on every write/delete attempt.
//! - Uses only the system-resolved container root (`ResolvedIcloudContainer`),
//!   never guessing `HOME` paths and never following `.icloud_setting.data_dir`.
//! - Runs all native inspection, listing, materialization requests, and
//!   coordinated reads off the main/UI thread, respecting cancellation tokens
//!   and verifying live opaque account equality (`token_equals` / `isEqual:`)
//!   before and after every coordinated read.
//! - Never infers an empty library from an unavailable, ungathered, or
//!   incomplete container listing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::sync::format::{
    LibraryId, ObjectKey, ProtectionMode, Sha256Digest, MAX_METADATA_OBJECT_BYTES,
};
use crate::sync::icloud_probe::is_off_main_thread;
use crate::sync::publish::{
    ConfirmationStatus, ObjectMeta, ObjectSummary, ProviderError, ProviderResult,
    PublicationRuntimeMode, PutOutcome, SyncObjectProvider,
};
use crate::sync::reconcile::canonical_rel_path_key;
use crate::sync::recovery::{
    validate_legacy_rel_path, LegacyAssetFileEntry, LegacyDeviceFileEntry, LegacySource,
    LegacySourceListing, RecoveryError, RecoveryResult, SourceCopyOutcome, SourceFileAvailability,
    SourceReadOutcome,
};

use super::{
    finalize_sha256, icloud_placeholder_path, is_confirmed_current, is_materialized_current,
    map_icloud_to_provider_err, normalize_placeholder_relative_path, open_regular_file_nofollow,
    sanitize_detail, sanitize_io_error, stream_hash_open_file, strip_documents_prefix,
    strip_icloud_placeholder_name, validate_scoped_prefix, DiscoveredLibrary, DownloadAvailability,
    FileIdentity, IcloudError, IcloudSystemBackend, OpaqueAccountToken, ResolvedIcloudContainer,
    UbiquitousItemState, DEFAULT_MIN_FREE_SPACE_BYTES, ICLOUD_DOCUMENTS_SUBDIR,
};

const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const MAX_LEGACY_METADATA_BYTES: u64 = MAX_METADATA_OBJECT_BYTES as u64;

/// Strictly read-only discovery summary of an iCloud ubiquity container under
/// `<container>/Documents/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerDiscovery {
    pub v2_libraries: Vec<DiscoveredLibrary>,
    pub has_legacy_files: bool,
    pub legacy_book_count: usize,
    pub legacy_metadata_count: usize,
    pub legacy_has_placeholders: bool,
    pub listing_complete: bool,
}

/// Read-only inspector over a system-resolved iCloud ubiquity container.
///
/// Accepts `ResolvedIcloudContainer` obtained under
/// `IcloudConsent::read_only_discovery()` (or upload consent) without ever
/// upgrading permissions, writing files, creating directories, or binding
/// destinations.
pub struct ReadOnlyIcloudInspector<B: IcloudSystemBackend> {
    backend: Arc<B>,
    container_root: PathBuf,
    canonical_container_root: PathBuf,
    observed_token: Arc<dyn OpaqueAccountToken>,
    cancel: Arc<AtomicBool>,
    min_free_space_bytes: u64,
}

impl<B: IcloudSystemBackend> ReadOnlyIcloudInspector<B> {
    pub fn new(
        backend: Arc<B>,
        resolved: ResolvedIcloudContainer,
        observed_token: Arc<dyn OpaqueAccountToken>,
        cancel: Arc<AtomicBool>,
        min_free_space_bytes: u64,
    ) -> Result<Self, IcloudError> {
        if resolved.is_native() != backend.is_native_production_backend() {
            return Err(IcloudError::ConsentRequired);
        }
        if cancel.load(Ordering::Acquire) {
            return Err(IcloudError::Cancelled);
        }
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }

        let container_root = resolved.root().to_path_buf();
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
            Some(ref tok) if tok.token_equals(observed_token.as_ref()) => {}
            Some(_) => return Err(IcloudError::AccountMismatch),
            None => return Err(IcloudError::AccountSignedOut),
        }

        Ok(Self {
            backend,
            container_root,
            canonical_container_root,
            observed_token,
            cancel,
            min_free_space_bytes: if min_free_space_bytes == 0 {
                DEFAULT_MIN_FREE_SPACE_BYTES
            } else {
                min_free_space_bytes
            },
        })
    }

    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    pub fn observed_token(&self) -> &Arc<dyn OpaqueAccountToken> {
        &self.observed_token
    }

    pub fn container_root(&self) -> &Path {
        &self.container_root
    }

    pub fn documents_root(&self) -> PathBuf {
        self.container_root.join(ICLOUD_DOCUMENTS_SUBDIR)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    fn check_operational(&self) -> Result<(), IcloudError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(IcloudError::Cancelled);
        }
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        let live = self.backend.current_account_token()?;
        match live {
            Some(ref tok) if tok.token_equals(self.observed_token.as_ref()) => Ok(()),
            Some(_) => Err(IcloudError::AccountMismatch),
            None => Err(IcloudError::AccountSignedOut),
        }
    }

    fn verify_no_symlinks_from_root(&self, target: &Path) -> Result<(), IcloudError> {
        verify_no_symlinks_under_root(
            &self.container_root,
            &self.canonical_container_root,
            target,
        )
    }

    /// Discover v2 libraries under `Documents/v2/libraries/` and legacy layout
    /// presence under `Documents/` (outside `Documents/v2/`) strictly read-only.
    ///
    /// Never creates remote directories and never infers an empty container
    /// when metadata gathering or directory listing is incomplete.
    pub fn discover_container(&self, timeout: Duration) -> Result<ContainerDiscovery, IcloudError> {
        self.check_operational()?;
        self.backend
            .ensure_metadata_gathered(&self.container_root, &self.cancel, timeout)?;
        self.check_operational()?;

        let docs_dir = self.documents_root();
        self.verify_no_symlinks_from_root(&docs_dir)?;
        let v2_libs_dir = docs_dir.join("v2").join("libraries");
        self.verify_no_symlinks_from_root(&v2_libs_dir)?;

        let v2_listing = self.backend.list_tree(&self.container_root, &v2_libs_dir)?;
        let docs_listing = self.backend.list_tree(&self.container_root, &docs_dir)?;
        self.check_operational()?;

        let mut listing_complete = v2_listing.listing_complete && docs_listing.listing_complete;
        let mut discovered_v2: BTreeMap<LibraryId, (bool, bool)> = BTreeMap::new();

        for entry in &v2_listing.entries {
            if entry.is_symlink {
                listing_complete = false;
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
                if LibraryId::parse(&logical).is_ok() {
                    listing_complete = false;
                }
                continue;
            }
            let Ok(lib_id) = LibraryId::parse(first_seg) else {
                continue;
            };
            let slot = discovered_v2.entry(lib_id).or_insert((false, false));
            if !entry.is_directory {
                if entry.is_placeholder {
                    slot.1 = true;
                } else {
                    slot.0 = true;
                }
            }
        }

        let mut legacy_books = BTreeSet::new();
        let mut legacy_metadata = BTreeSet::new();
        let mut legacy_has_placeholders = false;
        let mut has_legacy_files = false;

        for entry in &docs_listing.entries {
            let Some(doc_rel) = strip_documents_prefix(&entry.relative_path) else {
                continue;
            };
            let logical_rel = normalize_placeholder_relative_path(doc_rel);
            if logical_rel == "v2" || logical_rel.starts_with("v2/") {
                if matches!(logical_rel.as_str(), "v2" | "v2/libraries")
                    && (entry.is_symlink || entry.is_placeholder || doc_rel != logical_rel)
                {
                    listing_complete = false;
                }
                continue;
            }
            if entry.is_directory {
                if entry.is_symlink
                    && matches!(doc_rel, "books" | "covers" | "logs" | "devices")
                {
                    listing_complete = false;
                }
                continue;
            }
            if entry.is_symlink {
                listing_complete = false;
                continue;
            }
            let parts: Vec<&str> = logical_rel.split('/').collect();
            match parts.as_slice() {
                ["books"] | ["covers"] | ["logs"] | ["devices"]
                    if entry.is_placeholder || doc_rel.starts_with('.') =>
                {
                    listing_complete = false;
                }
                ["books", name] if !name.is_empty() && !name.starts_with('.') => {
                    has_legacy_files = true;
                    legacy_books.insert(canonical_rel_path_key(&logical_rel));
                    if entry.is_placeholder {
                        legacy_has_placeholders = true;
                    }
                }
                ["covers", name] if !name.is_empty() && !name.starts_with('.') => {
                    has_legacy_files = true;
                    if entry.is_placeholder {
                        legacy_has_placeholders = true;
                    }
                }
                ["logs", name] if !name.is_empty() && !name.starts_with('.') => {
                    has_legacy_files = true;
                    legacy_metadata.insert(canonical_rel_path_key(&logical_rel));
                    if entry.is_placeholder {
                        legacy_has_placeholders = true;
                    }
                }
                ["devices", name] if !name.is_empty() && !name.starts_with('.') => {
                    has_legacy_files = true;
                    legacy_metadata.insert(canonical_rel_path_key(&logical_rel));
                    if entry.is_placeholder {
                        legacy_has_placeholders = true;
                    }
                }
                ["quill.db"] | ["quill.db-wal"] | ["quill.db-shm"] | ["quill.db-journal"] => {
                    has_legacy_files = true;
                    legacy_metadata.insert(logical_rel);
                    if entry.is_placeholder {
                        legacy_has_placeholders = true;
                    }
                }
                _ => {}
            }
        }

        let v2_libraries = discovered_v2
            .into_iter()
            .map(
                |(library_id, (has_visible_objects, has_placeholders))| DiscoveredLibrary {
                    library_id,
                    has_visible_objects,
                    has_placeholders,
                },
            )
            .collect();

        Ok(ContainerDiscovery {
            v2_libraries,
            has_legacy_files,
            legacy_book_count: legacy_books.len(),
            legacy_metadata_count: legacy_metadata.len(),
            legacy_has_placeholders,
            listing_complete,
        })
    }

    /// Construct a genuinely read-only `SyncObjectProvider` scoped to
    /// `library_id` for M5a `preview_recovery`. All mutations fail closed.
    pub fn read_only_provider(
        &self,
        library_id: LibraryId,
        materialize_evicted: bool,
    ) -> ReadOnlyIcloudProvider<B> {
        ReadOnlyIcloudProvider {
            backend: Arc::clone(&self.backend),
            container_root: self.container_root.clone(),
            canonical_container_root: self.canonical_container_root.clone(),
            library_id,
            observed_token: Arc::clone(&self.observed_token),
            cancel: Arc::clone(&self.cancel),
            external_cancelled: Mutex::new(None),
            materialize_evicted,
            min_free_space_bytes: self.min_free_space_bytes,
            requested_downloads: Mutex::new(BTreeSet::new()),
            unresolved_placeholders: Mutex::new(BTreeSet::new()),
            unconfirmed_objects: Mutex::new(BTreeSet::new()),
            discovery_issues: Mutex::new(BTreeMap::new()),
        }
    }

    /// Construct a strictly read-only, native coordinated `LegacySource` over
    /// `<container>/Documents/` (ignoring `Documents/v2/`).
    pub fn legacy_source(&self, materialize_evicted: bool) -> IcloudLegacySource<B> {
        IcloudLegacySource {
            backend: Arc::clone(&self.backend),
            container_root: self.container_root.clone(),
            canonical_container_root: self.canonical_container_root.clone(),
            documents_root: self.documents_root(),
            observed_token: Arc::clone(&self.observed_token),
            cancel: Arc::clone(&self.cancel),
            materialize_evicted,
            min_free_space_bytes: self.min_free_space_bytes,
            requested_downloads: Mutex::new(BTreeSet::new()),
        }
    }
}

// -----------------------------------------------------------------------------
// ReadOnlyIcloudProvider<B>
// -----------------------------------------------------------------------------

/// Genuinely read-only `SyncObjectProvider` for discovery, listing, and
/// verified coordinated reads during preview without upload consent.
///
/// Rejects `put_immutable`, `put_immutable_file`, and `delete` fail-closed.
pub struct ReadOnlyIcloudProvider<B: IcloudSystemBackend> {
    backend: Arc<B>,
    container_root: PathBuf,
    canonical_container_root: PathBuf,
    library_id: LibraryId,
    observed_token: Arc<dyn OpaqueAccountToken>,
    cancel: Arc<AtomicBool>,
    external_cancelled: Mutex<Option<Arc<AtomicBool>>>,
    materialize_evicted: bool,
    min_free_space_bytes: u64,
    requested_downloads: Mutex<BTreeSet<String>>,
    unresolved_placeholders: Mutex<BTreeSet<ObjectKey>>,
    unconfirmed_objects: Mutex<BTreeSet<ObjectKey>>,
    discovery_issues: Mutex<BTreeMap<String, String>>,
}

impl<B: IcloudSystemBackend> ReadOnlyIcloudProvider<B> {
    fn documents_root(&self) -> PathBuf {
        self.container_root.join(ICLOUD_DOCUMENTS_SUBDIR)
    }

    fn is_any_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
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
        let live = self.backend.current_account_token()?;
        match live {
            Some(ref tok) if tok.token_equals(self.observed_token.as_ref()) => Ok(()),
            Some(_) => Err(IcloudError::AccountMismatch),
            None => Err(IcloudError::AccountSignedOut),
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

    fn maybe_request_download(&self, key: &ObjectKey, target_path: &Path) {
        const MAX_MATERIALIZATION_REQUESTS_PER_PASS: usize = 64;
        if !self.materialize_evicted || self.is_any_cancelled() {
            return;
        }
        let key_str = key.as_str();
        {
            let mut seen = self
                .requested_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if seen.len() >= MAX_MATERIALIZATION_REQUESTS_PER_PASS || !seen.insert(key_str) {
                return;
            }
        }
        if let Ok(Some(avail)) = self.backend.available_disk_bytes(&self.container_root) {
            if avail < self.min_free_space_bytes {
                return;
            }
        }
        let _ = self.backend.start_downloading(target_path);
    }

    fn resolve_safe_object_path(&self, key: &ObjectKey) -> ProviderResult<PathBuf> {
        if key.library_id() != &self.library_id {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::PathAliasingRejected,
            ));
        }
        let path = self.documents_root().join(key.as_str());
        verify_no_symlinks_under_root(&self.container_root, &self.canonical_container_root, &path)
            .map_err(|e| map_icloud_to_provider_err(key, e))?;
        Ok(path)
    }

    fn assert_exact_coordinated_path(
        &self,
        expected_target: &Path,
        coord_path: &Path,
    ) -> Result<(), IcloudError> {
        assert_exact_coordinated_path_under_library(
            &self.container_root,
            &self.canonical_container_root,
            &self.library_id,
            expected_target,
            coord_path,
        )
    }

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
}

impl<B: IcloudSystemBackend> SyncObjectProvider for ReadOnlyIcloudProvider<B> {
    fn put_immutable(&mut self, key: &ObjectKey, _bytes: &[u8]) -> ProviderResult<PutOutcome> {
        Err(ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: "read_only_provider_rejects_writes".to_string(),
        })
    }

    fn put_immutable_file(
        &mut self,
        key: &ObjectKey,
        _path: &Path,
        _expected: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        Err(ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: "read_only_provider_rejects_writes".to_string(),
        })
    }

    fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
        Err(ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: "read_only_provider_rejects_deletes".to_string(),
        })
    }

    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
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
        if !pre_state.exists {
            if icloud_placeholder_path(&target_path).is_some_and(|p| p.exists()) {
                self.record_placeholder(key);
                self.maybe_request_download(key, &target_path);
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "placeholder_pending".to_string(),
                });
            }
            return Ok(ConfirmationStatus::Missing);
        }
        if pre_state.has_unresolved_conflicts {
            return Err(map_icloud_to_provider_err(
                key,
                IcloudError::UnresolvedConflict,
            ));
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            self.record_placeholder(key);
            self.maybe_request_download(key, &target_path);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "placeholder_pending".to_string(),
            });
        }
        if !is_confirmed_current(&pre_state) {
            return Ok(ConfirmationStatus::Missing);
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
        self.clear_placeholder(key);
        Ok(ConfirmationStatus::Confirmed { meta })
    }

    fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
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
                self.maybe_request_download(key, &target_path);
                if let Ok(refreshed) = self.backend.item_state(&target_path) {
                    if is_confirmed_current(&refreshed)
                        && !refreshed.is_symlink
                        && !refreshed.has_unresolved_conflicts
                    {
                        let (meta, fd_id) = self
                            .coordinated_hash_file_with_identity(
                                &target_path,
                                refreshed.file_identity,
                            )
                            .map_err(|e| map_icloud_to_provider_err(key, e))?;
                        self.check_operational()
                            .map_err(|e| map_icloud_to_provider_err(key, e))?;
                        let post_state = self
                            .backend
                            .item_state(&target_path)
                            .map_err(|e| map_icloud_to_provider_err(key, e))?;
                        if post_state.file_identity == Some(fd_id)
                            && is_confirmed_current(&post_state)
                        {
                            self.clear_placeholder(key);
                            return Ok(Some(meta));
                        }
                    }
                }
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "placeholder_pending".to_string(),
                });
            }
            return Ok(None);
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            self.record_placeholder(key);
            self.maybe_request_download(key, &target_path);
            if let Ok(refreshed) = self.backend.item_state(&target_path) {
                if is_confirmed_current(&refreshed)
                    && !refreshed.is_symlink
                    && !refreshed.has_unresolved_conflicts
                {
                    let (meta, fd_id) = self
                        .coordinated_hash_file_with_identity(&target_path, refreshed.file_identity)
                        .map_err(|e| map_icloud_to_provider_err(key, e))?;
                    self.check_operational()
                        .map_err(|e| map_icloud_to_provider_err(key, e))?;
                    let post_state = self
                        .backend
                        .item_state(&target_path)
                        .map_err(|e| map_icloud_to_provider_err(key, e))?;
                    if post_state.file_identity == Some(fd_id) && is_confirmed_current(&post_state)
                    {
                        self.clear_placeholder(key);
                        return Ok(Some(meta));
                    }
                }
            }
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "placeholder_pending".to_string(),
            });
        }
        if pre_state.downloading_error.is_some() {
            self.record_placeholder(key);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "downloading_error".to_string(),
            });
        }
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
                self.maybe_request_download(key, &target_path);
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "placeholder_pending".to_string(),
                });
            }
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        }
        if pre_state.download_status != DownloadAvailability::Current || pre_state.is_downloading {
            self.record_placeholder(key);
            self.maybe_request_download(key, &target_path);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "placeholder_pending".to_string(),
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
                    if self.is_any_cancelled() {
                        return Err(IcloudError::Cancelled);
                    }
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
        self.clear_placeholder(key);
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
        if !pre_state.exists
            || pre_state.download_status != DownloadAvailability::Current
            || pre_state.is_downloading
        {
            if !pre_state.exists
                && !icloud_placeholder_path(&target_path).is_some_and(|p| p.exists())
            {
                return Err(ProviderError::NotFound {
                    key: Box::new(key.clone()),
                });
            }
            self.record_placeholder(key);
            self.maybe_request_download(key, &target_path);
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason: "placeholder_pending".to_string(),
            });
        }
        if !is_confirmed_current(&pre_state) {
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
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
                    if self.is_any_cancelled() {
                        return Err(IcloudError::Cancelled);
                    }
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
        self.clear_placeholder(key);
        Ok(written)
    }

    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
        validate_scoped_prefix(&self.library_id, prefix)?;
        self.check_operational()
            .map_err(|e| ProviderError::Transient {
                key: Box::new(ObjectKey::blob(
                    self.library_id.clone(),
                    Sha256Digest::from_bytes(&[]),
                )),
                reason: e.category_code().to_string(),
            })?;

        self.clear_discovery_issues_for_prefix(prefix);

        let trimmed = prefix.trim_end_matches('/');
        let dir_path = self.documents_root().join(trimmed);
        verify_no_symlinks_under_root(
            &self.container_root,
            &self.canonical_container_root,
            &dir_path,
        )
        .map_err(|e| ProviderError::InvalidPrefix {
            prefix: format!("rejected({}): {prefix}", e.category_code()),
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

        if let Ok(mut ph) = self.unresolved_placeholders.lock() {
            ph.retain(|k| !k.as_str().starts_with(prefix));
        }
        if let Ok(mut unconf) = self.unconfirmed_objects.lock() {
            unconf.retain(|k| !k.as_str().starts_with(prefix));
        }

        let mut results: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
        for entry in listing.entries {
            if self.is_any_cancelled() {
                return Err(ProviderError::Transient {
                    key: Box::new(ObjectKey::blob(
                        self.library_id.clone(),
                        Sha256Digest::from_bytes(&[]),
                    )),
                    reason: IcloudError::Cancelled.category_code().to_string(),
                });
            }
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
                continue;
            };
            if key.library_id() != &self.library_id {
                continue;
            }
            let abs_path = self.documents_root().join(&logical_rel);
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
                self.maybe_request_download(&key, &abs_path);
                continue;
            }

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
                continue;
            }
            if state.download_status != DownloadAvailability::Current || state.is_downloading {
                self.record_placeholder(&key);
                if matches!(key, ObjectKey::Manifest { .. }) {
                    self.record_discovery_issue(key.as_str(), "unresolved_manifest_placeholder");
                } else if matches!(key, ObjectKey::MigrationBaseline { .. }) {
                    self.record_discovery_issue(
                        key.as_str(),
                        "unresolved_migration_baseline_placeholder",
                    );
                }
                self.maybe_request_download(&key, &abs_path);
                continue;
            }
            if !is_confirmed_current(&state) {
                if let Ok(mut unconf) = self.unconfirmed_objects.lock() {
                    unconf.insert(key);
                }
                continue;
            }

            match self.coordinated_hash_file_with_identity(&abs_path, state.file_identity) {
                Ok((meta, fd_id)) => match self.backend.item_state(&abs_path) {
                    Ok(post_state)
                        if post_state.file_identity == Some(fd_id)
                            && is_confirmed_current(&post_state) =>
                    {
                        results.insert(key, meta);
                    }
                    _ => {
                        self.record_discovery_issue(key.as_str(), "state_changed_during_list");
                    }
                },
                Err(err) => {
                    self.record_discovery_issue(
                        key.as_str(),
                        format!("list_read_failed:{}", err.category_code()),
                    );
                    self.record_placeholder(&key);
                }
            }
        }

        Ok(results
            .into_iter()
            .map(|(key, meta)| ObjectSummary { key, meta })
            .collect())
    }

    fn verify_complete_writer_manifest_coverage(
        &self,
        _writer_prefix: &str,
        _visible_confirmed_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
        _accounted_staged_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
    ) -> ProviderResult<bool> {
        Ok(false)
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
        self.check_operational()
            .map_err(|e| ProviderError::Transient {
                key: Box::new(ObjectKey::blob(
                    self.library_id.clone(),
                    Sha256Digest::from_bytes(&[]),
                )),
                reason: e.category_code().to_string(),
            })?;
        if let Ok(mut map) = self.discovery_issues.lock() {
            map.remove("__siblings__");
        }
        let libs_dir = self.documents_root().join("v2").join("libraries");
        verify_no_symlinks_under_root(
            &self.container_root,
            &self.canonical_container_root,
            &libs_dir,
        )
        .map_err(|e| ProviderError::Transient {
            key: Box::new(ObjectKey::blob(
                self.library_id.clone(),
                Sha256Digest::from_bytes(&[]),
            )),
            reason: e.category_code().to_string(),
        })?;
        let listing = match self.backend.list_tree(&self.container_root, &libs_dir) {
            Ok(l) => l,
            Err(err) => {
                self.record_discovery_issue(
                    "__siblings__",
                    format!("sibling_discovery_failed:{}", err.category_code()),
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
            self.record_discovery_issue("__siblings__", "incomplete_sibling_listing");
        }
        let mut siblings = BTreeSet::new();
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
                    if lib_id != self.library_id {
                        siblings.insert(lib_id);
                    } else {
                        self.record_discovery_issue(
                            ObjectKey::library_prefix(&self.library_id),
                            "remote_library_missing",
                        );
                    }
                }
                continue;
            }
            let Ok(lib_id) = LibraryId::parse(first_seg) else {
                continue;
            };
            if lib_id != self.library_id {
                siblings.insert(lib_id);
            }
        }
        Ok(siblings.into_iter().collect())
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
                detail: "draft_or_simulator_runtime_rejected_by_read_only_icloud_provider"
                    .to_string(),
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
// IcloudLegacySource<B>
// -----------------------------------------------------------------------------

/// Strictly read-only, native coordinated `LegacySource` reading the actual
/// legacy layout (`Documents/logs/`, `Documents/devices/`, `Documents/books/`,
/// `Documents/covers/`, and optional `Documents/quill.db`) under the
/// system-resolved ubiquity container.
///
/// Ignores `Documents/v2/`, never follows `.icloud_setting.data_dir`, never
/// calls `coordinate_write`, and supports cancellable reads and bounded
/// placeholder materialization.
pub struct IcloudLegacySource<B: IcloudSystemBackend> {
    backend: Arc<B>,
    container_root: PathBuf,
    canonical_container_root: PathBuf,
    documents_root: PathBuf,
    observed_token: Arc<dyn OpaqueAccountToken>,
    cancel: Arc<AtomicBool>,
    materialize_evicted: bool,
    min_free_space_bytes: u64,
    requested_downloads: Mutex<BTreeSet<String>>,
}

impl<B: IcloudSystemBackend> IcloudLegacySource<B> {
    fn check_operational(&self) -> RecoveryResult<()> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(RecoveryError::Cancelled {
                reason: "legacy_icloud_inspection_cancelled".to_string(),
            });
        }
        if !is_off_main_thread() {
            return Err(RecoveryError::CorruptState(
                IcloudError::MainThreadForbidden.category_code().to_string(),
            ));
        }
        match self.backend.current_account_token() {
            Ok(Some(ref tok)) if tok.token_equals(self.observed_token.as_ref()) => Ok(()),
            Ok(Some(_)) => Err(RecoveryError::AccountChanged {
                expected: "bound_icloud_account".to_string(),
                observed: Some("unmatched_icloud_account".to_string()),
            }),
            Ok(None) => Err(RecoveryError::AccountChanged {
                expected: "bound_icloud_account".to_string(),
                observed: None,
            }),
            Err(err) => Err(RecoveryError::CorruptState(err.category_code().to_string())),
        }
    }

    fn resolve_legacy_abs_path(&self, rel_path: &str) -> RecoveryResult<PathBuf> {
        validate_legacy_rel_path(rel_path)?;
        let abs = self.documents_root.join(rel_path);
        verify_no_symlinks_under_root(&self.container_root, &self.canonical_container_root, &abs)
            .map_err(|e| RecoveryError::InvalidLegacyPath {
                path: format!("{} ({rel_path})", e.category_code()),
            })?;
        Ok(abs)
    }

    fn assert_exact_legacy_coordinated_path(
        &self,
        expected_target: &Path,
        coord_path: &Path,
    ) -> Result<(), IcloudError> {
        assert_exact_coordinated_path_under_documents(
            &self.container_root,
            &self.canonical_container_root,
            expected_target,
            coord_path,
        )
    }

    fn maybe_request_download(&self, rel_path: &str, abs_path: &Path) -> bool {
        const MAX_MATERIALIZATION_REQUESTS_PER_PASS: usize = 64;
        if !self.materialize_evicted || self.cancel.load(Ordering::Acquire) {
            return false;
        }
        {
            let mut seen = self
                .requested_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if seen.len() >= MAX_MATERIALIZATION_REQUESTS_PER_PASS
                || !seen.insert(rel_path.to_string())
            {
                return false;
            }
        }
        if let Ok(Some(avail)) = self.backend.available_disk_bytes(&self.container_root) {
            if avail < self.min_free_space_bytes {
                return false;
            }
        }
        self.backend.start_downloading(abs_path).is_ok()
    }

    fn classify_item_availability(
        &self,
        rel_path: &str,
        abs_path: &Path,
        listed_placeholder: bool,
    ) -> RecoveryResult<SourceFileAvailability> {
        self.check_operational()?;
        let mut state = match self.backend.item_state(abs_path) {
            Ok(s) => s,
            Err(err) => {
                return Ok(SourceFileAvailability::Unavailable {
                    reason: err.category_code().to_string(),
                });
            }
        };

        let needs_download = listed_placeholder
            || !state.exists
            || state.download_status != DownloadAvailability::Current
            || state.is_downloading;

        if needs_download
            && !state.is_symlink
            && !state.has_unresolved_conflicts
            && state.downloading_error.is_none()
            && self.maybe_request_download(rel_path, abs_path)
        {
            if let Ok(refreshed) = self.backend.item_state(abs_path) {
                state = refreshed;
            }
        }

        if state.is_symlink {
            return Ok(SourceFileAvailability::Unavailable {
                reason: "symlink_rejected".to_string(),
            });
        }
        if state.has_unresolved_conflicts {
            return Ok(SourceFileAvailability::Unavailable {
                reason: "unresolved_conflict".to_string(),
            });
        }
        if let Some((kind, _)) = state.downloading_error {
            return Ok(SourceFileAvailability::Unavailable {
                reason: format!("downloading_error_{}", kind.as_str()),
            });
        }
        if !state.exists {
            if listed_placeholder || icloud_placeholder_path(abs_path).is_some_and(|p| p.exists()) {
                return Ok(SourceFileAvailability::EvictedPlaceholder);
            }
            return Ok(SourceFileAvailability::Unavailable {
                reason: "missing".to_string(),
            });
        }
        if state.download_status != DownloadAvailability::Current || state.is_downloading {
            return Ok(SourceFileAvailability::EvictedPlaceholder);
        }
        if !state.is_regular_file {
            return Ok(SourceFileAvailability::Unavailable {
                reason: "non_regular_file".to_string(),
            });
        }
        Ok(SourceFileAvailability::Readable)
    }

    fn prepare_materialized_state(
        &self,
        rel_path: &str,
        abs_path: &Path,
    ) -> RecoveryResult<Result<UbiquitousItemState, SourceReadOutcome>> {
        self.check_operational()?;
        let mut state = match self.backend.item_state(abs_path) {
            Ok(s) => s,
            Err(err) => {
                return Ok(Err(SourceReadOutcome::Unavailable {
                    reason: err.category_code().to_string(),
                }));
            }
        };

        if !state.exists {
            if icloud_placeholder_path(abs_path).is_some_and(|p| p.exists()) {
                if self.maybe_request_download(rel_path, abs_path) {
                    if let Ok(refreshed) = self.backend.item_state(abs_path) {
                        state = refreshed;
                    }
                }
                if !is_materialized_current(&state) {
                    return Ok(Err(SourceReadOutcome::EvictedPlaceholder));
                }
            } else {
                return Ok(Err(SourceReadOutcome::Missing));
            }
        }

        if state.is_symlink {
            return Ok(Err(SourceReadOutcome::Unavailable {
                reason: "symlink_rejected".to_string(),
            }));
        }
        if state.has_unresolved_conflicts {
            return Ok(Err(SourceReadOutcome::Unavailable {
                reason: "unresolved_conflict".to_string(),
            }));
        }
        if let Some((kind, _)) = state.downloading_error {
            return Ok(Err(SourceReadOutcome::Unavailable {
                reason: format!("downloading_error_{}", kind.as_str()),
            }));
        }
        if state.download_status != DownloadAvailability::Current || state.is_downloading {
            if self.maybe_request_download(rel_path, abs_path) {
                if let Ok(refreshed) = self.backend.item_state(abs_path) {
                    state = refreshed;
                }
            }
            if !is_materialized_current(&state) {
                return Ok(Err(SourceReadOutcome::EvictedPlaceholder));
            }
        }
        if !state.is_regular_file {
            return Ok(Err(SourceReadOutcome::Unavailable {
                reason: "non_regular_file".to_string(),
            }));
        }
        Ok(Ok(state))
    }
}

impl<B: IcloudSystemBackend> LegacySource for IcloudLegacySource<B> {
    fn source_label(&self) -> &str {
        "icloud-legacy-container"
    }

    fn source_root_path(&self) -> Option<&Path> {
        Some(&self.documents_root)
    }

    fn list_entries(&self) -> RecoveryResult<LegacySourceListing> {
        self.check_operational()?;
        let mut listing = LegacySourceListing::default();

        if let Err(err) = verify_no_symlinks_under_root(
            &self.container_root,
            &self.canonical_container_root,
            &self.documents_root,
        ) {
            listing.listing_incomplete = Some(err.category_code().to_string());
            return Ok(listing);
        }

        let raw_listing = match self
            .backend
            .list_tree(&self.container_root, &self.documents_root)
        {
            Ok(l) => l,
            Err(err) => {
                listing.listing_incomplete = Some(err.category_code().to_string());
                return Ok(listing);
            }
        };

        if !raw_listing.listing_complete {
            listing.listing_incomplete = Some("incomplete_icloud_listing".to_string());
        }

        let mut snapshots_by_key: BTreeMap<String, LegacyDeviceFileEntry> = BTreeMap::new();
        let mut logs_by_key: BTreeMap<String, LegacyDeviceFileEntry> = BTreeMap::new();
        let mut devs_by_key: BTreeMap<String, LegacyDeviceFileEntry> = BTreeMap::new();
        let mut books_by_key: BTreeMap<String, LegacyAssetFileEntry> = BTreeMap::new();
        let mut covers_by_key: BTreeMap<String, LegacyAssetFileEntry> = BTreeMap::new();

        for entry in &raw_listing.entries {
            self.check_operational()?;
            let Some(doc_rel) = strip_documents_prefix(&entry.relative_path) else {
                continue;
            };
            if doc_rel == "v2" || doc_rel.starts_with("v2/") {
                continue;
            }
            if entry.is_directory {
                if entry.is_symlink
                    && matches!(doc_rel, "logs" | "devices" | "books" | "covers")
                {
                    listing.listing_incomplete =
                        Some(format!("symlinked legacy directory {doc_rel}"));
                }
                continue;
            }

            let logical_rel = normalize_placeholder_relative_path(doc_rel);
            let parts: Vec<&str> = logical_rel.split('/').collect();

            // Filter to recognized legacy layout entries BEFORE calling
            // `classify_item_availability` so unrelated placeholders in the
            // container NEVER trigger `start_downloading` or burn budget!
            let recognized = match parts.as_slice() {
                ["quill.db"] | ["quill.db-wal"] => true,
                ["logs", name] if !name.starts_with('.') => {
                    name.strip_suffix(".snapshot.json")
                        .is_some_and(|d| !d.is_empty())
                        || name.strip_suffix(".jsonl").is_some_and(|d| !d.is_empty())
                }
                ["devices", name] if !name.starts_with('.') => {
                    name.strip_suffix(".json").is_some_and(|d| !d.is_empty())
                }
                ["books", name] | ["covers", name]
                    if !name.is_empty() && !name.starts_with('.') =>
                {
                    true
                }
                _ => false,
            };
            if !recognized {
                continue;
            }

            let abs_path = self.documents_root.join(&logical_rel);
            let availability = if entry.is_symlink {
                SourceFileAvailability::Unavailable {
                    reason: "symlink_rejected".to_string(),
                }
            } else {
                self.classify_item_availability(&logical_rel, &abs_path, entry.is_placeholder)?
            };

            match parts.as_slice() {
                ["quill.db"] => {
                    listing.legacy_db = Some(availability);
                }
                ["quill.db-wal"] => {
                    listing.legacy_db_wal = Some(availability);
                }
                ["logs", name] if !name.starts_with('.') => {
                    if let Some(dev) = name.strip_suffix(".snapshot.json") {
                        if !dev.is_empty() {
                            insert_legacy_device_entry(
                                &mut snapshots_by_key,
                                dev,
                                logical_rel.clone(),
                                availability,
                                "snapshots",
                            );
                        }
                    } else if let Some(dev) = name.strip_suffix(".jsonl") {
                        if !dev.is_empty() {
                            insert_legacy_device_entry(
                                &mut logs_by_key,
                                dev,
                                logical_rel.clone(),
                                availability,
                                "logs",
                            );
                        }
                    }
                }
                ["devices", name] if !name.starts_with('.') => {
                    if let Some(dev) = name.strip_suffix(".json") {
                        if !dev.is_empty() {
                            insert_legacy_device_entry(
                                &mut devs_by_key,
                                dev,
                                logical_rel.clone(),
                                availability,
                                "device manifests",
                            );
                        }
                    }
                }
                ["books", name] if !name.is_empty() && !name.starts_with('.') => {
                    insert_legacy_asset_entry(&mut books_by_key, logical_rel.clone(), availability);
                }
                ["covers", name] if !name.is_empty() && !name.starts_with('.') => {
                    insert_legacy_asset_entry(&mut covers_by_key, logical_rel.clone(), availability);
                }
                _ => {}
            }
        }

        listing.snapshots = snapshots_by_key.into_values().collect();
        listing.logs = logs_by_key.into_values().collect();
        listing.devices = devs_by_key.into_values().collect();
        listing.books = books_by_key.into_values().collect();
        listing.covers = covers_by_key.into_values().collect();
        Ok(listing)
    }

    fn read_bytes(&self, rel_path: &str) -> RecoveryResult<SourceReadOutcome> {
        let abs_path = self.resolve_legacy_abs_path(rel_path)?;
        let pre_state = match self.prepare_materialized_state(rel_path, &abs_path)? {
            Ok(s) => s,
            Err(outcome) => return Ok(outcome),
        };

        let is_metadata = rel_path.starts_with("logs/") || rel_path.starts_with("devices/");
        let mut out_bytes: Option<(Vec<u8>, FileIdentity)> = None;
        let coord_res = self
            .backend
            .coordinate_read(&abs_path, true, &mut |coord_path| {
                if self.cancel.load(Ordering::Acquire) {
                    return Err(IcloudError::Cancelled);
                }
                self.assert_exact_legacy_coordinated_path(&abs_path, coord_path)?;
                let (mut f, fd_id) = open_regular_file_nofollow(coord_path)?;
                if let Some(expected) = pre_state.file_identity {
                    if fd_id != expected {
                        return Err(IcloudError::Io {
                            code: "file_identity_changed_mid_read".to_string(),
                        });
                    }
                }
                if is_metadata && fd_id.byte_length > MAX_LEGACY_METADATA_BYTES {
                    return Err(IcloudError::Io {
                        code: "legacy_metadata_exceeds_limit".to_string(),
                    });
                }
                let mut buf =
                    Vec::with_capacity((fd_id.byte_length as usize).min(STREAM_BUFFER_BYTES));
                let mut chunk = vec![0u8; STREAM_BUFFER_BYTES];
                loop {
                    if self.cancel.load(Ordering::Acquire) {
                        return Err(IcloudError::Cancelled);
                    }
                    let n = f.read(&mut chunk).map_err(|e| sanitize_io_error(&e))?;
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if is_metadata && (buf.len() as u64) > MAX_LEGACY_METADATA_BYTES {
                        return Err(IcloudError::Io {
                            code: "legacy_metadata_exceeds_limit".to_string(),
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
            });

        if let Err(err) = coord_res {
            return match err {
                IcloudError::Cancelled => Err(RecoveryError::Cancelled {
                    reason: "legacy_read_cancelled".to_string(),
                }),
                IcloudError::AccountMismatch | IcloudError::AccountSignedOut => {
                    Err(RecoveryError::AccountChanged {
                        expected: "bound_icloud_account".to_string(),
                        observed: None,
                    })
                }
                other => Ok(SourceReadOutcome::Unavailable {
                    reason: other.category_code().to_string(),
                }),
            };
        }

        self.check_operational()?;
        let Some((bytes, fd_id)) = out_bytes else {
            return Ok(SourceReadOutcome::Unavailable {
                reason: "coordinator_accessor_not_invoked".to_string(),
            });
        };
        let post_state = match self.backend.item_state(&abs_path) {
            Ok(s) => s,
            Err(err) => {
                return Ok(SourceReadOutcome::Unavailable {
                    reason: err.category_code().to_string(),
                });
            }
        };
        if post_state.file_identity != Some(fd_id) || !is_materialized_current(&post_state) {
            return Ok(SourceReadOutcome::Unavailable {
                reason: "state_changed_mid_read".to_string(),
            });
        }
        Ok(SourceReadOutcome::Bytes(bytes))
    }

    fn copy_asset_to_file(&self, rel_path: &str, dest: &Path) -> RecoveryResult<SourceCopyOutcome> {
        let abs_path = self.resolve_legacy_abs_path(rel_path)?;
        let pre_state = match self.prepare_materialized_state(rel_path, &abs_path)? {
            Ok(s) => s,
            Err(SourceReadOutcome::EvictedPlaceholder) => {
                return Ok(SourceCopyOutcome::EvictedPlaceholder);
            }
            Err(SourceReadOutcome::Missing) => return Ok(SourceCopyOutcome::Missing),
            Err(SourceReadOutcome::Unavailable { reason }) => {
                return Ok(SourceCopyOutcome::Unavailable { reason });
            }
            Err(SourceReadOutcome::Bytes(_)) => unreachable!(),
        };

        if let Some(parent) = dest.parent() {
            if let Ok(Some(avail)) = self.backend.available_disk_bytes(parent) {
                let needed = pre_state
                    .file_size
                    .unwrap_or(0)
                    .saturating_add(self.min_free_space_bytes);
                if avail < needed {
                    return Err(RecoveryError::InsufficientSpace {
                        required_bytes: needed,
                        available_bytes: avail,
                    });
                }
            }
        }

        let mut copied: Option<(u64, Sha256Digest, FileIdentity)> = None;
        let coord_res = self
            .backend
            .coordinate_read(&abs_path, true, &mut |coord_path| {
                if self.cancel.load(Ordering::Acquire) {
                    return Err(IcloudError::Cancelled);
                }
                self.assert_exact_legacy_coordinated_path(&abs_path, coord_path)?;
                let (mut input, fd_id) = open_regular_file_nofollow(coord_path)?;
                if let Some(expected) = pre_state.file_identity {
                    if fd_id != expected {
                        return Err(IcloudError::Io {
                            code: "file_identity_changed_mid_read".to_string(),
                        });
                    }
                }
                let mut output = File::create(dest).map_err(|e| sanitize_io_error(&e))?;
                let mut hasher = Sha256::new();
                let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
                let mut total = 0u64;
                loop {
                    if self.cancel.load(Ordering::Acquire) {
                        return Err(IcloudError::Cancelled);
                    }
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
                output.flush().map_err(|e| sanitize_io_error(&e))?;
                if total != fd_id.byte_length {
                    return Err(IcloudError::Io {
                        code: "file_identity_changed_mid_read".to_string(),
                    });
                }
                copied = Some((total, finalize_sha256(hasher), fd_id));
                Ok(())
            });

        if let Err(err) = coord_res {
            let _ = fs::remove_file(dest);
            return match err {
                IcloudError::Cancelled => Err(RecoveryError::Cancelled {
                    reason: "legacy_copy_cancelled".to_string(),
                }),
                IcloudError::AccountMismatch | IcloudError::AccountSignedOut => {
                    Err(RecoveryError::AccountChanged {
                        expected: "bound_icloud_account".to_string(),
                        observed: None,
                    })
                }
                IcloudError::LowDiskSpace => Err(RecoveryError::InsufficientSpace {
                    required_bytes: pre_state.file_size.unwrap_or(0),
                    available_bytes: 0,
                }),
                other => Ok(SourceCopyOutcome::Unavailable {
                    reason: other.category_code().to_string(),
                }),
            };
        }

        if let Err(err) = self.check_operational() {
            let _ = fs::remove_file(dest);
            return Err(err);
        }
        let Some((byte_length, digest, fd_id)) = copied else {
            let _ = fs::remove_file(dest);
            return Ok(SourceCopyOutcome::Unavailable {
                reason: "coordinator_accessor_not_invoked".to_string(),
            });
        };
        let post_state = match self.backend.item_state(&abs_path) {
            Ok(s) => s,
            Err(err) => {
                let _ = fs::remove_file(dest);
                return Ok(SourceCopyOutcome::Unavailable {
                    reason: err.category_code().to_string(),
                });
            }
        };
        if post_state.file_identity != Some(fd_id) || !is_materialized_current(&post_state) {
            let _ = fs::remove_file(dest);
            return Ok(SourceCopyOutcome::Unavailable {
                reason: "state_changed_mid_copy".to_string(),
            });
        }
        Ok(SourceCopyOutcome::Copied {
            byte_length,
            digest,
        })
    }
}

// -----------------------------------------------------------------------------
// Shared path containment helpers
// -----------------------------------------------------------------------------

fn insert_legacy_device_entry(
    map: &mut BTreeMap<String, LegacyDeviceFileEntry>,
    dev: &str,
    rel_path: String,
    availability: SourceFileAvailability,
    kind_label: &str,
) {
    let key = canonical_rel_path_key(&rel_path);
    if let Some(prev) = map.get_mut(&key) {
        if prev.rel_path != rel_path {
            prev.availability = SourceFileAvailability::Unavailable {
                reason: format!("ambiguous_case_colliding_{kind_label}"),
            };
        } else if prev.availability != SourceFileAvailability::Readable
            && availability == SourceFileAvailability::Readable
        {
            prev.availability = availability;
        }
    } else {
        map.insert(
            key,
            LegacyDeviceFileEntry {
                device_id: dev.to_string(),
                rel_path,
                availability,
            },
        );
    }
}

fn insert_legacy_asset_entry(
    map: &mut BTreeMap<String, LegacyAssetFileEntry>,
    rel_path: String,
    availability: SourceFileAvailability,
) {
    let key = canonical_rel_path_key(&rel_path);
    if let Some(prev) = map.get_mut(&key) {
        if prev.rel_path != rel_path {
            prev.availability = SourceFileAvailability::Unavailable {
                reason: "ambiguous_case_colliding_assets".to_string(),
            };
        } else if prev.availability != SourceFileAvailability::Readable
            && availability == SourceFileAvailability::Readable
        {
            prev.availability = availability;
        }
    } else {
        map.insert(
            key,
            LegacyAssetFileEntry {
                rel_path,
                availability,
            },
        );
    }
}

pub(super) fn strip_container_prefix<'a>(
    container_root: &'a Path,
    canonical_container_root: &'a Path,
    target: &'a Path,
) -> Result<(&'a Path, &'a Path), IcloudError> {
    if let Ok(rel) = target.strip_prefix(container_root) {
        return Ok((container_root, rel));
    }
    if let Ok(rel) = target.strip_prefix(canonical_container_root) {
        return Ok((canonical_container_root, rel));
    }
    Err(IcloudError::PathAliasingRejected)
}

pub(super) fn verify_no_symlinks_under_root(
    container_root: &Path,
    canonical_container_root: &Path,
    target: &Path,
) -> Result<(), IcloudError> {
    let (base_root, rel) = strip_container_prefix(container_root, canonical_container_root, target)?;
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
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => return Err(sanitize_io_error(&e)),
                }
            }
            _ => return Err(IcloudError::PathAliasingRejected),
        }
    }
    let canon = fs::canonicalize(&deepest_existing).map_err(|e| sanitize_io_error(&e))?;
    if !canon.starts_with(canonical_container_root) {
        return Err(IcloudError::PathAliasingRejected);
    }
    Ok(())
}

fn assert_exact_coordinated_path_under_library(
    container_root: &Path,
    canonical_container_root: &Path,
    library_id: &LibraryId,
    expected_target: &Path,
    coord_path: &Path,
) -> Result<(), IcloudError> {
    let (_, expected_rel) =
        strip_container_prefix(container_root, canonical_container_root, expected_target)?;
    let (_, coord_rel) =
        strip_container_prefix(container_root, canonical_container_root, coord_path)?;
    if coord_rel != expected_rel
        || coord_path.file_name().is_none()
        || coord_path.file_name() != expected_target.file_name()
    {
        return Err(IcloudError::PathAliasingRejected);
    }
    verify_no_symlinks_under_root(container_root, canonical_container_root, coord_path)?;
    let (Some(exp_parent), Some(coord_parent)) = (expected_target.parent(), coord_path.parent())
    else {
        return Err(IcloudError::PathAliasingRejected);
    };
    let exp_canon = fs::canonicalize(exp_parent).map_err(|e| sanitize_io_error(&e))?;
    let coord_canon = fs::canonicalize(coord_parent).map_err(|e| sanitize_io_error(&e))?;
    if coord_canon != exp_canon {
        return Err(IcloudError::PathAliasingRejected);
    }
    let expected_lib_root = canonical_container_root
        .join(ICLOUD_DOCUMENTS_SUBDIR)
        .join("v2")
        .join("libraries")
        .join(library_id.as_str());
    if !coord_canon.starts_with(&expected_lib_root) {
        return Err(IcloudError::PathAliasingRejected);
    }
    Ok(())
}

fn assert_exact_coordinated_path_under_documents(
    container_root: &Path,
    canonical_container_root: &Path,
    expected_target: &Path,
    coord_path: &Path,
) -> Result<(), IcloudError> {
    let (_, expected_rel) =
        strip_container_prefix(container_root, canonical_container_root, expected_target)?;
    let (_, coord_rel) =
        strip_container_prefix(container_root, canonical_container_root, coord_path)?;
    if coord_rel != expected_rel
        || coord_path.file_name().is_none()
        || coord_path.file_name() != expected_target.file_name()
    {
        return Err(IcloudError::PathAliasingRejected);
    }
    verify_no_symlinks_under_root(container_root, canonical_container_root, coord_path)?;
    let (Some(exp_parent), Some(coord_parent)) = (expected_target.parent(), coord_path.parent())
    else {
        return Err(IcloudError::PathAliasingRejected);
    };
    let exp_canon = fs::canonicalize(exp_parent).map_err(|e| sanitize_io_error(&e))?;
    let coord_canon = fs::canonicalize(coord_parent).map_err(|e| sanitize_io_error(&e))?;
    if coord_canon != exp_canon {
        return Err(IcloudError::PathAliasingRejected);
    }
    let expected_docs_root = canonical_container_root.join(ICLOUD_DOCUMENTS_SUBDIR);
    if !coord_canon.starts_with(&expected_docs_root) {
        return Err(IcloudError::PathAliasingRejected);
    }
    // Never allow legacy reads to traverse into `Documents/v2`.
    let v2_root = expected_docs_root.join("v2");
    if coord_canon.starts_with(&v2_root) {
        return Err(IcloudError::PathAliasingRejected);
    }
    Ok(())
}

#[allow(dead_code)]
fn _keep_strip_helper_referenced(name: &str) -> &str {
    strip_icloud_placeholder_name(name)
}
