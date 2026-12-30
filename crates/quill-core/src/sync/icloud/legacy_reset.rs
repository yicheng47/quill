//! Safe, scoped full reset of the earlier Quill iCloud library (#395).
//!
//! Safety & ownership invariants:
//! - Identifies legacy ownership strictly by the earlier Quill storage layout
//!   under `<container>/Documents/`:
//!   - `Documents/books/<file>` (book files, placeholders, unreadable/corrupt)
//!   - `Documents/covers/<file>` (cover files, placeholders, unreadable/corrupt)
//!   - `Documents/logs/<file>` (snapshots, JSONL logs, unreadable/incompatible)
//!   - `Documents/devices/<file>` (device records, unreadable/incompatible)
//!   - `Documents/quill.db`, `quill.db-wal`, `quill.db-shm`, `quill.db-journal`
//!     (and their `.name.icloud` placeholders)
//!   - The four legacy directories themselves: `Documents/books`,
//!     `Documents/covers`, `Documents/logs`, `Documents/devices`.
//! - A failed content parse NEVER exempts an owned legacy file from deletion.
//! - Stops fail-closed whenever enumeration is incomplete (`listing_complete ==
//!   false`) or ownership is uncertain (symlinks, directory placeholders like
//!   `.books.icloud`, non-directory legacy dirs, nested subdirectories inside
//!   legacy dirs, unknown hidden dotfiles inside legacy dirs, or non-regular
//!   special files).
//! - NEVER deletes or follows paths outside legacy scope: protects unrelated
//!   files/folders under `Documents/`, the container root, `Documents/` itself,
//!   all of `Documents/v2/**`, and the local library (`local_dir`).
//! - NEVER accepts caller-supplied arbitrary paths for deletion.
//! - NEVER materializes evicted placeholders (`start_downloading` is never
//!   called here).
//! - Uses `coordinate_write(..., for_deleting = true)` for each legacy file and
//!   non-recursive `fs::remove_dir` for empty legacy directories, checking live
//!   account identity, cancellation, symlink-free containment, and pre-unlink
//!   `FileIdentity` before every deletion.
//! - Always rechecks the container after deletion and reports verified
//!   completion ONLY when zero legacy files and zero legacy directories remain
//!   under a complete listing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::sync::format::{Sha256Digest, MAX_METADATA_OBJECT_BYTES};
use crate::sync::icloud_probe::is_off_main_thread;
use crate::sync::merge::BookFormat;
use crate::sync::recovery::inventory::{verify_readable_book_bytes, verify_readable_cover_bytes};
use crate::sync::recovery::{
    LegacyEvent, LegacySnapshot, LEGACY_EVENT_SCHEMA_VERSION, LEGACY_SNAPSHOT_SCHEMA_VERSION,
};

use super::read_only::{strip_container_prefix, verify_no_symlinks_under_root};
use super::{
    file_identity_from_metadata, finalize_sha256, is_icloud_placeholder_name,
    open_regular_file_nofollow, sanitize_io_error, stream_hash_open_file, strip_documents_prefix,
    strip_icloud_placeholder_name, DownloadAvailability, FileIdentity, IcloudError,
    IcloudSystemBackend, OpaqueAccountToken, ResolvedIcloudContainer, ICLOUD_DOCUMENTS_SUBDIR,
};

pub const LEGACY_DIR_NAMES: &[&str] = &["books", "covers", "logs", "devices"];
pub const LEGACY_ROOT_DB_FILES: &[&str] = &[
    "quill.db",
    "quill.db-wal",
    "quill.db-shm",
    "quill.db-journal",
];

const MAX_READABILITY_PROBE_BOOK_BYTES: u64 = 64 * 1024 * 1024;
const MAX_READABILITY_PROBE_COVER_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LegacyResetFileCategory {
    Books,
    Covers,
    Records,
}

impl LegacyResetFileCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Books => "books",
            Self::Covers => "covers",
            Self::Records => "records",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyResetFileEntry {
    /// Exact container-relative path on disk (e.g. `Documents/books/.a.epub.icloud`
    /// or `Documents/logs/corrupt.jsonl`). Never supplied by IPC callers.
    pub on_disk_rel_path: String,
    pub category: LegacyResetFileCategory,
    pub is_placeholder: bool,
    pub is_unreadable: bool,
    pub file_identity: Option<FileIdentity>,
    pub content_digest: Option<Sha256Digest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyResetInventory {
    pub files: Vec<LegacyResetFileEntry>,
    /// Existing legacy directories strictly within
    /// `Documents/{books,covers,logs,devices}`.
    pub directories: Vec<String>,
    /// macOS Finder `.DS_Store` files inside the 4 legacy directories only.
    pub finder_metadata_paths: Vec<String>,
    pub book_files: usize,
    pub cover_files: usize,
    pub record_files: usize,
    pub unreadable_files: usize,
    pub placeholder_files: usize,
    pub inventory_fingerprint: Sha256Digest,
}

impl LegacyResetInventory {
    pub fn total_files(&self) -> usize {
        self.files.len()
    }

    pub fn directory_count(&self) -> usize {
        self.directories.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.directories.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredV2Presence {
    /// Bound v2 library ID under `Documents/v2/libraries/<library_id>`.
    pub library_id: String,
    /// Exact container-relative path to this Mac's verified manifest file
    /// (e.g., `"Documents/v2/libraries/default/writers/<wid>/manifests/<gen>.json"`).
    pub manifest_rel_path: String,
}

/// Narrow live-binding validity callback invoked before each deletion step and
/// inside every coordinated delete accessor before unlinking.
pub type LegacyResetBindingGuard<'a> = &'a (dyn Fn() -> Result<(), LegacyResetError> + Sync);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyResetError {
    Icloud(IcloudError),
    IncompleteDiscovery,
    DriftDetected,
    BindingInvalidated,
    VerifiedLibraryMissing,
    UncertainOwnership(&'static str),
    UnsafePath(&'static str),
}

impl LegacyResetError {
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::Icloud(e) => match e {
                IcloudError::AccountSignedOut => "account_signed_out",
                IcloudError::AccountMismatch => "account_mismatch",
                IcloudError::AmbiguousSiblingLibraries => "ambiguous_sibling_libraries",
                IcloudError::Cancelled => "cancelled",
                IcloudError::ContainerUnavailable | IcloudError::ContainerTimedOut => {
                    "container_unavailable"
                }
                IcloudError::Offline => "offline",
                IcloudError::PermissionDenied => "permission_denied",
                IcloudError::SymlinkRejected | IcloudError::PathAliasingRejected => {
                    "unsafe_legacy_path"
                }
                IcloudError::Io { code }
                    if matches!(
                        code.as_str(),
                        "legacy_file_changed_before_delete"
                            | "legacy_file_missing_before_delete"
                    ) =>
                {
                    "legacy_files_changed"
                }
                IcloudError::Io { code } if code == "legacy_reset_binding_invalidated" => {
                    "invalid_reset_handle"
                }
                IcloudError::Io { code } if code == "legacy_reset_v2_missing" => {
                    "upload_not_verified"
                }
                IcloudError::MainThreadForbidden => "internal_error",
                _ => "legacy_reset_failed",
            },
            Self::IncompleteDiscovery => "incomplete_discovery",
            Self::DriftDetected => "legacy_files_changed",
            Self::BindingInvalidated => "invalid_reset_handle",
            Self::VerifiedLibraryMissing => "upload_not_verified",
            Self::UncertainOwnership(_) => "uncertain_legacy_ownership",
            Self::UnsafePath(_) => "unsafe_legacy_path",
        }
    }
}

impl From<IcloudError> for LegacyResetError {
    fn from(value: IcloudError) -> Self {
        Self::Icloud(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyResetExecutionOutcome {
    VerifiedComplete {
        removed_files: usize,
        removed_directories: usize,
    },
    Incomplete {
        attempted_files: usize,
        removed_files: usize,
        remaining_files: usize,
        remaining_directories: usize,
        post_inventory: Option<LegacyResetInventory>,
        error_code: String,
    },
}

/// Strictly validate that a container-relative path is an owned legacy FILE
/// inside `Documents/{books,covers,logs,devices}/<flat-file>` or a root legacy
/// database file `Documents/quill.db*` (including `.name.icloud` placeholders).
/// Never allows `Documents`, `Documents/v2/**`, nested subdirs, hidden non-placeholder
/// dotfiles, or path traversal.
pub fn validate_legacy_reset_file_rel_path(
    rel_path: &str,
) -> Result<LegacyResetFileCategory, LegacyResetError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
        || rel_path.contains("//")
        || rel_path.contains('\0')
    {
        return Err(LegacyResetError::UnsafePath("malformed_rel_path"));
    }
    let Some(doc_rel) = strip_documents_prefix(rel_path) else {
        return Err(LegacyResetError::UnsafePath("outside_documents"));
    };
    if doc_rel.is_empty() || doc_rel == "v2" || doc_rel.starts_with("v2/") {
        return Err(LegacyResetError::UnsafePath("protected_v2_or_root"));
    }
    let parts: Vec<&str> = doc_rel.split('/').collect();
    if parts.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err(LegacyResetError::UnsafePath("traversal_segment"));
    }
    match parts.as_slice() {
        [raw_name] => {
            let logical = strip_icloud_placeholder_name(raw_name);
            if LEGACY_ROOT_DB_FILES.contains(&logical) {
                Ok(LegacyResetFileCategory::Records)
            } else {
                Err(LegacyResetError::UnsafePath("unowned_documents_root_file"))
            }
        }
        [dir_name, raw_name] if LEGACY_DIR_NAMES.contains(dir_name) => {
            let logical = if is_icloud_placeholder_name(raw_name) {
                strip_icloud_placeholder_name(raw_name)
            } else {
                raw_name
            };
            if logical.is_empty() || logical.starts_with('.') {
                return Err(LegacyResetError::UncertainOwnership(
                    "unknown_hidden_legacy_entry",
                ));
            }
            match *dir_name {
                "books" => Ok(LegacyResetFileCategory::Books),
                "covers" => Ok(LegacyResetFileCategory::Covers),
                "logs" | "devices" => Ok(LegacyResetFileCategory::Records),
                _ => unreachable!(),
            }
        }
        [dir_name, ..] if LEGACY_DIR_NAMES.contains(dir_name) => Err(
            LegacyResetError::UncertainOwnership("nested_legacy_directory"),
        ),
        _ => Err(LegacyResetError::UnsafePath("outside_legacy_layout")),
    }
}

/// Strictly validate that a container-relative path is one of the four legacy
/// directories (`Documents/books`, `Documents/covers`, `Documents/logs`,
/// `Documents/devices`) and never `Documents`, `Documents/v2`, or the container root.
pub fn validate_legacy_reset_dir_rel_path(rel_path: &str) -> Result<(), LegacyResetError> {
    if matches!(
        rel_path,
        "Documents/books" | "Documents/covers" | "Documents/logs" | "Documents/devices"
    ) {
        Ok(())
    } else {
        Err(LegacyResetError::UnsafePath("non_legacy_directory"))
    }
}

fn validate_finder_metadata_rel_path(rel_path: &str) -> Result<(), LegacyResetError> {
    if matches!(
        rel_path,
        "Documents/books/.DS_Store"
            | "Documents/covers/.DS_Store"
            | "Documents/logs/.DS_Store"
            | "Documents/devices/.DS_Store"
    ) {
        Ok(())
    } else {
        Err(LegacyResetError::UnsafePath("invalid_finder_metadata_path"))
    }
}

fn canonical_or_lexical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn paths_alias_or_nest(a: &Path, b: &Path) -> bool {
    let ca = canonical_or_lexical(a);
    let cb = canonical_or_lexical(b);
    ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca)
}

fn check_operational<B: IcloudSystemBackend>(
    backend: &B,
    observed_token: &dyn OpaqueAccountToken,
    cancel: &AtomicBool,
) -> Result<(), LegacyResetError> {
    if cancel.load(Ordering::Acquire) {
        return Err(LegacyResetError::Icloud(IcloudError::Cancelled));
    }
    if !is_off_main_thread() {
        return Err(LegacyResetError::Icloud(IcloudError::MainThreadForbidden));
    }
    match backend.current_account_token()? {
        Some(ref live) if live.token_equals(observed_token) => Ok(()),
        Some(_) => Err(LegacyResetError::Icloud(IcloudError::AccountMismatch)),
        None => Err(LegacyResetError::Icloud(IcloudError::AccountSignedOut)),
    }
}

fn validate_container_and_local_separation(
    container_root: &Path,
    local_dir: Option<&Path>,
) -> Result<PathBuf, LegacyResetError> {
    let root_meta = fs::symlink_metadata(container_root)
        .map_err(|_| LegacyResetError::Icloud(IcloudError::ContainerUnavailable))?;
    if root_meta.file_type().is_symlink() {
        return Err(LegacyResetError::UnsafePath("container_root_symlink"));
    }
    if !root_meta.is_dir() {
        return Err(LegacyResetError::Icloud(IcloudError::ContainerUnavailable));
    }
    let canonical_container =
        fs::canonicalize(container_root).map_err(|e| LegacyResetError::Icloud(sanitize_io_error(&e)))?;
    let docs_dir = container_root.join(ICLOUD_DOCUMENTS_SUBDIR);
    verify_no_symlinks_under_root(container_root, &canonical_container, &docs_dir)?;
    if let Ok(docs_meta) = fs::symlink_metadata(&docs_dir) {
        if docs_meta.file_type().is_symlink() {
            return Err(LegacyResetError::UnsafePath("documents_symlink"));
        }
        if !docs_meta.is_dir() {
            return Err(LegacyResetError::UncertainOwnership("documents_not_dir"));
        }
    }
    let v2_dir = docs_dir.join("v2");
    if let Ok(v2_meta) = fs::symlink_metadata(&v2_dir) {
        if v2_meta.file_type().is_symlink() {
            return Err(LegacyResetError::UnsafePath("v2_dir_symlink"));
        }
    }
    if let Some(local) = local_dir {
        if paths_alias_or_nest(container_root, local) || paths_alias_or_nest(&docs_dir, local) {
            return Err(LegacyResetError::UnsafePath("container_aliases_local_library"));
        }
    }
    Ok(canonical_container)
}

/// Strictly read-only scan of all earlier Quill legacy files and directories
/// under `<container>/Documents/`.
///
/// Never calls `start_downloading`, never modifies files, never follows
/// symlinks, and fails closed on incomplete listings or uncertain ownership.
pub fn scan_legacy_reset_inventory<B: IcloudSystemBackend>(
    backend: &B,
    resolved: &ResolvedIcloudContainer,
    observed_token: &dyn OpaqueAccountToken,
    local_dir: Option<&Path>,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<LegacyResetInventory, LegacyResetError> {
    if resolved.is_native() != backend.is_native_production_backend() {
        return Err(LegacyResetError::Icloud(IcloudError::ConsentRequired));
    }
    check_operational(backend, observed_token, cancel)?;
    let container_root = resolved.root();
    let canonical_container = validate_container_and_local_separation(container_root, local_dir)?;

    backend.ensure_metadata_gathered(container_root, cancel, timeout)?;
    check_operational(backend, observed_token, cancel)?;

    let docs_dir = container_root.join(ICLOUD_DOCUMENTS_SUBDIR);
    let listing = backend.list_tree(container_root, &docs_dir)?;
    check_operational(backend, observed_token, cancel)?;
    if !listing.listing_complete {
        return Err(LegacyResetError::IncompleteDiscovery);
    }

    let mut legacy_dirs = BTreeSet::new();
    let mut finder_meta_set = BTreeSet::new();
    let mut file_candidates: Vec<(String, LegacyResetFileCategory, bool)> = Vec::new();
    let mut seen_rel_paths = BTreeSet::new();

    for entry in &listing.entries {
        check_operational(backend, observed_token, cancel)?;
        let Some(doc_rel) = strip_documents_prefix(&entry.relative_path) else {
            continue;
        };
        let logical_v2 = super::normalize_placeholder_relative_path(doc_rel);
        if doc_rel.is_empty() || logical_v2 == "v2" || logical_v2.starts_with("v2/") {
            if matches!(logical_v2.as_str(), "v2" | "v2/libraries") {
                if entry.is_symlink {
                    return Err(LegacyResetError::UnsafePath("v2_dir_symlink"));
                }
                if entry.is_placeholder || doc_rel != logical_v2 {
                    return Err(LegacyResetError::IncompleteDiscovery);
                }
            }
            continue;
        }
        let parts: Vec<&str> = doc_rel.split('/').collect();
        if parts.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
            return Err(LegacyResetError::UnsafePath("traversal_segment"));
        }

        match parts.as_slice() {
            [top] => {
                let logical_top = strip_icloud_placeholder_name(top);
                if LEGACY_DIR_NAMES.contains(top) {
                    if entry.is_symlink {
                        return Err(LegacyResetError::UnsafePath("legacy_dir_symlink"));
                    }
                    if !entry.is_directory {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_dir_not_directory",
                        ));
                    }
                    legacy_dirs.insert(entry.relative_path.clone());
                } else if is_icloud_placeholder_name(top) && LEGACY_DIR_NAMES.contains(&logical_top)
                {
                    // A placeholder representing an entire legacy directory means
                    // its contents cannot be enumerated safely.
                    return Err(LegacyResetError::UncertainOwnership(
                        "legacy_dir_placeholder",
                    ));
                } else if LEGACY_ROOT_DB_FILES.contains(&logical_top) {
                    if entry.is_symlink {
                        return Err(LegacyResetError::UnsafePath("legacy_db_symlink"));
                    }
                    if entry.is_directory {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_db_is_directory",
                        ));
                    }
                    let cat = validate_legacy_reset_file_rel_path(&entry.relative_path)?;
                    if seen_rel_paths.insert(entry.relative_path.clone()) {
                        file_candidates.push((
                            entry.relative_path.clone(),
                            cat,
                            entry.is_placeholder || is_icloud_placeholder_name(top),
                        ));
                    }
                }
                // All other top-level files/directories under `Documents/` are
                // unrelated user files and stay strictly protected & ignored.
            }
            [dir_name, child] if LEGACY_DIR_NAMES.contains(dir_name) => {
                if entry.is_symlink {
                    return Err(LegacyResetError::UnsafePath("legacy_entry_symlink"));
                }
                if entry.is_directory {
                    return Err(LegacyResetError::UncertainOwnership(
                        "nested_legacy_directory",
                    ));
                }
                if *child == ".DS_Store" {
                    validate_finder_metadata_rel_path(&entry.relative_path)?;
                    let abs = container_root.join(&entry.relative_path);
                    verify_no_symlinks_under_root(container_root, &canonical_container, &abs)?;
                    let meta = fs::symlink_metadata(&abs)
                        .map_err(|e| LegacyResetError::Icloud(sanitize_io_error(&e)))?;
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(LegacyResetError::UnsafePath("invalid_finder_metadata"));
                    }
                    finder_meta_set.insert(entry.relative_path.clone());
                    continue;
                }
                let cat = validate_legacy_reset_file_rel_path(&entry.relative_path)?;
                if seen_rel_paths.insert(entry.relative_path.clone()) {
                    file_candidates.push((
                        entry.relative_path.clone(),
                        cat,
                        entry.is_placeholder || is_icloud_placeholder_name(child),
                    ));
                }
            }
            [dir_name, ..] if LEGACY_DIR_NAMES.contains(dir_name) => {
                return Err(LegacyResetError::UncertainOwnership(
                    "nested_legacy_directory",
                ));
            }
            _ => {
                // Nested entries inside unrelated user directories at `Documents/<other>/...`
                // are strictly outside legacy scope and protected.
            }
        }
    }

    // Deterministic deletion order: books -> covers -> devices -> logs -> root db.
    file_candidates.sort_by(|a, b| legacy_delete_sort_key(&a.0).cmp(&legacy_delete_sort_key(&b.0)));

    let mut files = Vec::with_capacity(file_candidates.len());
    let mut book_files = 0usize;
    let mut cover_files = 0usize;
    let mut record_files = 0usize;
    let mut unreadable_files = 0usize;
    let mut placeholder_files = 0usize;

    for (rel_path, category, listed_placeholder) in file_candidates {
        check_operational(backend, observed_token, cancel)?;
        let abs_path = container_root.join(&rel_path);
        verify_no_symlinks_under_root(container_root, &canonical_container, &abs_path)?;
        let disk_meta = fs::symlink_metadata(&abs_path)
            .map_err(|e| LegacyResetError::Icloud(sanitize_io_error(&e)))?;
        if disk_meta.file_type().is_symlink() {
            return Err(LegacyResetError::UnsafePath("legacy_entry_symlink"));
        }
        if !disk_meta.is_file() {
            return Err(LegacyResetError::UncertainOwnership(
                "legacy_entry_non_regular_file",
            ));
        }

        let file_identity = Some(file_identity_from_metadata(&disk_meta));
        let item_state = backend.item_state(&abs_path).ok();
        if item_state.as_ref().is_some_and(|s| s.is_symlink) {
            return Err(LegacyResetError::UnsafePath("legacy_entry_symlink"));
        }

        let is_placeholder = listed_placeholder
            || item_state.as_ref().is_some_and(|s| {
                s.download_status != DownloadAvailability::Current || s.is_downloading
            });
        let has_transfer_problem = item_state
            .as_ref()
            .is_some_and(|s| s.downloading_error.is_some() || s.has_unresolved_conflicts);

        let (is_unreadable, content_digest) = if is_placeholder {
            // Never call `start_downloading` or open evicted content; hash disk
            // placeholder bytes only if the entry itself is an actual `.icloud` file.
            let ph_digest = if abs_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_icloud_placeholder_name)
            {
                open_regular_file_nofollow(&abs_path)
                    .and_then(|(mut f, _)| stream_hash_open_file(&mut f))
                    .ok()
                    .map(|m| m.digest)
            } else {
                None
            };
            (has_transfer_problem, ph_digest)
        } else {
            let digest = open_regular_file_nofollow(&abs_path)
                .and_then(|(mut f, _)| stream_hash_open_file(&mut f))
                .ok()
                .map(|m| m.digest);
            let unreadable = has_transfer_problem
                || !probe_materialized_legacy_file_readable(&rel_path, &abs_path, category);
            (unreadable, digest)
        };

        match category {
            LegacyResetFileCategory::Books => book_files += 1,
            LegacyResetFileCategory::Covers => cover_files += 1,
            LegacyResetFileCategory::Records => record_files += 1,
        }
        if is_placeholder {
            placeholder_files += 1;
        }
        if is_unreadable {
            unreadable_files += 1;
        }

        files.push(LegacyResetFileEntry {
            on_disk_rel_path: rel_path,
            category,
            is_placeholder,
            is_unreadable,
            file_identity,
            content_digest,
        });
    }

    let directories: Vec<String> = legacy_dirs.into_iter().collect();
    let finder_metadata_paths: Vec<String> = finder_meta_set.into_iter().collect();

    // Lightweight post-hash membership & FileIdentity verification so any new
    // sibling, vanished target, or modified file during lengthy hashing fails
    // closed as `DriftDetected` instead of returning an inconsistent snapshot.
    let expected_membership = build_membership_map(&files, &directories, &finder_metadata_paths);
    let post_hash_membership = snapshot_legacy_membership(
        backend,
        container_root,
        &canonical_container,
        observed_token,
        cancel,
        None,
    )?;
    if post_hash_membership != expected_membership {
        return Err(LegacyResetError::DriftDetected);
    }

    let inventory_fingerprint =
        compute_inventory_fingerprint(&files, &directories, &finder_metadata_paths);

    Ok(LegacyResetInventory {
        files,
        directories,
        finder_metadata_paths,
        book_files,
        cover_files,
        record_files,
        unreadable_files,
        placeholder_files,
        inventory_fingerprint,
    })
}

fn build_membership_map(
    files: &[LegacyResetFileEntry],
    directories: &[String],
    finder_metadata_paths: &[String],
) -> BTreeMap<String, Option<FileIdentity>> {
    let mut map = BTreeMap::new();
    for f in files {
        map.insert(format!("F:{}", f.on_disk_rel_path), f.file_identity);
    }
    for d in directories {
        map.insert(format!("D:{d}"), None);
    }
    for m in finder_metadata_paths {
        map.insert(format!("M:{m}"), None);
    }
    map
}

/// Fast, zero-content-hashing membership & `FileIdentity` snapshot of the
/// entire legacy scope under `<container>/Documents/` used to catch delayed
/// additions, vanished targets, identity changes, or a disappeared verified v2
/// library/manifest both at scan completion and between every deletion step.
fn snapshot_legacy_membership<B: IcloudSystemBackend>(
    backend: &B,
    container_root: &Path,
    canonical_container: &Path,
    observed_token: &dyn OpaqueAccountToken,
    cancel: &AtomicBool,
    required_v2: Option<&RequiredV2Presence>,
) -> Result<BTreeMap<String, Option<FileIdentity>>, LegacyResetError> {
    check_operational(backend, observed_token, cancel)?;
    let docs_dir = container_root.join(ICLOUD_DOCUMENTS_SUBDIR);
    verify_no_symlinks_under_root(container_root, canonical_container, &docs_dir)?;
    let listing = backend.list_tree(container_root, &docs_dir)?;
    check_operational(backend, observed_token, cancel)?;
    if !listing.listing_complete {
        return Err(LegacyResetError::IncompleteDiscovery);
    }

    let mut out = BTreeMap::new();
    let mut verified_legacy_dirs: BTreeSet<&str> = BTreeSet::new();
    let mut saw_required_manifest = false;

    for entry in &listing.entries {
        let Some(doc_rel) = strip_documents_prefix(&entry.relative_path) else {
            continue;
        };
        let logical_top = super::normalize_placeholder_relative_path(doc_rel);
        if logical_top == "v2" || logical_top.starts_with("v2/") {
            if matches!(logical_top.as_str(), "v2" | "v2/libraries") {
                if entry.is_symlink {
                    return Err(LegacyResetError::UnsafePath("v2_dir_symlink"));
                }
                if entry.is_placeholder || doc_rel != logical_top {
                    return Err(LegacyResetError::IncompleteDiscovery);
                }
            }
            if let Some(req) = required_v2 {
                if let Some(after_libs) = logical_top.strip_prefix("v2/libraries/") {
                    let lib_seg = after_libs.split('/').next().unwrap_or("");
                    if !lib_seg.is_empty() && lib_seg != ".DS_Store" && lib_seg != req.library_id {
                        return Err(LegacyResetError::Icloud(
                            IcloudError::AmbiguousSiblingLibraries,
                        ));
                    }
                }
                if entry.relative_path == req.manifest_rel_path
                    && !entry.is_symlink
                    && !entry.is_directory
                    && !entry.is_placeholder
                {
                    saw_required_manifest = true;
                }
            }
            continue;
        }
        let parts: Vec<&str> = doc_rel.split('/').collect();
        if parts.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
            return Err(LegacyResetError::UnsafePath("traversal_segment"));
        }
        match parts.as_slice() {
            [name] => {
                let is_ph = is_icloud_placeholder_name(name);
                let logical = if is_ph {
                    strip_icloud_placeholder_name(name)
                } else {
                    *name
                };
                if LEGACY_DIR_NAMES.contains(&logical) {
                    if is_ph || entry.is_placeholder {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_directory_placeholder",
                        ));
                    }
                    if entry.is_symlink {
                        return Err(LegacyResetError::UnsafePath("legacy_dir_symlink"));
                    }
                    if !entry.is_directory {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_dir_not_directory",
                        ));
                    }
                    let abs = container_root.join(&entry.relative_path);
                    if verified_legacy_dirs.insert(logical) {
                        verify_no_symlinks_under_root(container_root, canonical_container, &abs)?;
                    }
                    let meta = fs::symlink_metadata(&abs)
                        .map_err(|e| LegacyResetError::Icloud(sanitize_io_error(&e)))?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(LegacyResetError::UnsafePath("legacy_dir_symlink"));
                    }
                    out.insert(format!("D:{}", entry.relative_path), None);
                } else if LEGACY_ROOT_DB_FILES.contains(&logical) {
                    if entry.is_symlink {
                        return Err(LegacyResetError::UnsafePath("legacy_db_symlink"));
                    }
                    if entry.is_directory {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_db_is_directory",
                        ));
                    }
                    // `Documents` is already symlink-verified above; lstat the leaf only.
                    let abs = container_root.join(&entry.relative_path);
                    let meta = fs::symlink_metadata(&abs)
                        .map_err(|_| LegacyResetError::DriftDetected)?;
                    if meta.file_type().is_symlink() {
                        return Err(LegacyResetError::UnsafePath("legacy_entry_symlink"));
                    }
                    if !meta.is_file() {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_entry_non_regular_file",
                        ));
                    }
                    out.insert(
                        format!("F:{}", entry.relative_path),
                        Some(file_identity_from_metadata(&meta)),
                    );
                }
            }
            [dir_name, child] if LEGACY_DIR_NAMES.contains(dir_name) => {
                if entry.is_symlink {
                    return Err(LegacyResetError::UnsafePath("legacy_entry_symlink"));
                }
                if entry.is_directory {
                    return Err(LegacyResetError::UncertainOwnership(
                        "nested_legacy_directory",
                    ));
                }
                // Verify each present legacy parent directory at most once per snapshot.
                if verified_legacy_dirs.insert(dir_name) {
                    let parent_abs = docs_dir.join(dir_name);
                    verify_no_symlinks_under_root(
                        container_root,
                        canonical_container,
                        &parent_abs,
                    )?;
                }
                if *child == ".DS_Store" {
                    validate_finder_metadata_rel_path(&entry.relative_path)?;
                    out.insert(format!("M:{}", entry.relative_path), None);
                } else {
                    let _ = validate_legacy_reset_file_rel_path(&entry.relative_path)?;
                    let abs = container_root.join(&entry.relative_path);
                    let meta = fs::symlink_metadata(&abs)
                        .map_err(|_| LegacyResetError::DriftDetected)?;
                    if meta.file_type().is_symlink() {
                        return Err(LegacyResetError::UnsafePath("legacy_entry_symlink"));
                    }
                    if !meta.is_file() {
                        return Err(LegacyResetError::UncertainOwnership(
                            "legacy_entry_non_regular_file",
                        ));
                    }
                    out.insert(
                        format!("F:{}", entry.relative_path),
                        Some(file_identity_from_metadata(&meta)),
                    );
                }
            }
            [dir_name, ..] if LEGACY_DIR_NAMES.contains(dir_name) => {
                return Err(LegacyResetError::UncertainOwnership(
                    "nested_legacy_directory",
                ));
            }
            _ => {}
        }
    }

    if required_v2.is_some() && !saw_required_manifest {
        return Err(LegacyResetError::VerifiedLibraryMissing);
    }

    Ok(out)
}

fn legacy_delete_sort_key(rel_path: &str) -> (u8, &str) {
    if rel_path.starts_with("Documents/books/") {
        (0, rel_path)
    } else if rel_path.starts_with("Documents/covers/") {
        (1, rel_path)
    } else if rel_path.starts_with("Documents/devices/") {
        (2, rel_path)
    } else if rel_path.starts_with("Documents/logs/") {
        (3, rel_path)
    } else {
        (4, rel_path)
    }
}

fn compute_inventory_fingerprint(
    files: &[LegacyResetFileEntry],
    directories: &[String],
    finder_metadata_paths: &[String],
) -> Sha256Digest {
    let mut hasher = Sha256::new();
    hasher.update(b"quill-legacy-reset-inventory-v1:");
    for f in files {
        hasher.update(b"F|");
        hasher.update(f.on_disk_rel_path.as_bytes());
        hasher.update(b"|");
        hasher.update(f.category.as_str().as_bytes());
        hasher.update(if f.is_placeholder { b"|P|" } else { b"|M|" });
        if let Some(id) = f.file_identity {
            hasher.update(id.dev.to_be_bytes());
            hasher.update(id.ino.to_be_bytes());
            hasher.update(id.byte_length.to_be_bytes());
            hasher.update(id.mtime_sec.to_be_bytes());
            hasher.update(id.mtime_nsec.to_be_bytes());
        } else {
            hasher.update(b"NOID");
        }
        hasher.update(b"|");
        if let Some(ref dig) = f.content_digest {
            hasher.update(dig.as_bytes());
        } else {
            hasher.update(b"NODIGEST");
        }
        hasher.update(b"\n");
    }
    for d in directories {
        hasher.update(b"D|");
        hasher.update(d.as_bytes());
        hasher.update(b"\n");
    }
    for m in finder_metadata_paths {
        hasher.update(b"M|");
        hasher.update(m.as_bytes());
        hasher.update(b"\n");
    }
    finalize_sha256(hasher)
}

fn probe_materialized_legacy_file_readable(
    rel_path: &str,
    abs_path: &Path,
    category: LegacyResetFileCategory,
) -> bool {
    let Ok((mut file, id)) = open_regular_file_nofollow(abs_path) else {
        return false;
    };
    let doc_rel = strip_documents_prefix(rel_path).unwrap_or(rel_path);
    match category {
        LegacyResetFileCategory::Books => {
            if id.byte_length == 0 {
                return false;
            }
            let lower = doc_rel.to_ascii_lowercase();
            let fmt = if lower.ends_with(".epub") {
                BookFormat::Epub
            } else if lower.ends_with(".pdf") {
                BookFormat::Pdf
            } else {
                return false;
            };
            if id.byte_length > MAX_READABILITY_PROBE_BOOK_BYTES {
                let mut header = [0u8; 16];
                let Ok(n) = file.read(&mut header) else {
                    return false;
                };
                return match fmt {
                    BookFormat::Epub => n >= 4 && &header[..4] == b"PK\x03\x04",
                    BookFormat::Pdf => n >= 5 && &header[..5] == b"%PDF-",
                };
            }
            let mut bytes = Vec::with_capacity(id.byte_length as usize);
            if file.read_to_end(&mut bytes).is_err() {
                return false;
            }
            verify_readable_book_bytes(&bytes, fmt).is_ok()
        }
        LegacyResetFileCategory::Covers => {
            if id.byte_length == 0 || id.byte_length > MAX_READABILITY_PROBE_COVER_BYTES {
                return false;
            }
            let mut bytes = Vec::with_capacity(id.byte_length as usize);
            if file.read_to_end(&mut bytes).is_err() {
                return false;
            }
            verify_readable_cover_bytes(&bytes).is_ok()
        }
        LegacyResetFileCategory::Records => {
            if let Some(name) = doc_rel.strip_prefix("logs/") {
                if id.byte_length == 0 || id.byte_length > MAX_METADATA_OBJECT_BYTES as u64 {
                    return false;
                }
                let mut bytes = Vec::with_capacity(id.byte_length as usize);
                if file.read_to_end(&mut bytes).is_err() {
                    return false;
                }
                if name.ends_with(".snapshot.json") {
                    serde_json::from_slice::<LegacySnapshot>(&bytes)
                        .is_ok_and(|s| s.v == LEGACY_SNAPSHOT_SCHEMA_VERSION)
                } else if name.ends_with(".jsonl") {
                    let Ok(text) = std::str::from_utf8(&bytes) else {
                        return false;
                    };
                    for line in text.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<LegacyEvent>(trimmed) {
                            Ok(ev) if ev.v == LEGACY_EVENT_SCHEMA_VERSION => {}
                            _ => return false,
                        }
                    }
                    true
                } else {
                    false
                }
            } else if let Some(name) = doc_rel.strip_prefix("devices/") {
                if !name.ends_with(".json")
                    || id.byte_length == 0
                    || id.byte_length > MAX_METADATA_OBJECT_BYTES as u64
                {
                    return false;
                }
                let mut bytes = Vec::with_capacity(id.byte_length as usize);
                if file.read_to_end(&mut bytes).is_err() {
                    return false;
                }
                serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|v| {
                    v.as_object().is_some_and(|obj| {
                        obj.get("device_uuid")
                            .and_then(|u| u.as_str())
                            .is_some_and(|u| !u.trim().is_empty())
                    })
                })
            } else if doc_rel == "quill.db" {
                if id.byte_length < 16 {
                    return false;
                }
                let mut hdr = [0u8; 16];
                file.read_exact(&mut hdr).is_ok() && &hdr == b"SQLite format 3\0"
            } else if doc_rel == "quill.db-wal" {
                if id.byte_length == 0 {
                    return true;
                }
                if id.byte_length < 4 {
                    return false;
                }
                let mut magic = [0u8; 4];
                if file.read_exact(&mut magic).is_err() {
                    return false;
                }
                let val = u32::from_be_bytes(magic);
                val == 0x377f_0682 || val == 0x377f_0683
            } else {
                // `quill.db-shm` or `quill.db-journal`: readable if open succeeded.
                true
            }
        }
    }
}

fn assert_exact_coordinated_legacy_file_path(
    container_root: &Path,
    canonical_container: &Path,
    expected_rel_path: &str,
    expected_target: &Path,
    coord_path: &Path,
    allow_finder_metadata: bool,
) -> Result<(), IcloudError> {
    if allow_finder_metadata {
        validate_finder_metadata_rel_path(expected_rel_path)
            .map_err(|_| IcloudError::PathAliasingRejected)?;
    } else {
        validate_legacy_reset_file_rel_path(expected_rel_path)
            .map_err(|_| IcloudError::PathAliasingRejected)?;
    }
    let (_, expected_rel) =
        strip_container_prefix(container_root, canonical_container, expected_target)?;
    let (_, coord_rel) = strip_container_prefix(container_root, canonical_container, coord_path)?;
    if coord_rel != expected_rel
        || coord_path.file_name().is_none()
        || coord_path.file_name() != expected_target.file_name()
    {
        return Err(IcloudError::PathAliasingRejected);
    }
    verify_no_symlinks_under_root(container_root, canonical_container, coord_path)?;
    let (Some(exp_parent), Some(coord_parent)) = (expected_target.parent(), coord_path.parent())
    else {
        return Err(IcloudError::PathAliasingRejected);
    };
    let exp_canon = fs::canonicalize(exp_parent).map_err(|e| sanitize_io_error(&e))?;
    let coord_canon = fs::canonicalize(coord_parent).map_err(|e| sanitize_io_error(&e))?;
    if coord_canon != exp_canon {
        return Err(IcloudError::PathAliasingRejected);
    }
    let docs_canon = canonical_container.join(ICLOUD_DOCUMENTS_SUBDIR);
    if !coord_canon.starts_with(&docs_canon) {
        return Err(IcloudError::PathAliasingRejected);
    }
    let v2_canon = docs_canon.join("v2");
    if coord_canon.starts_with(&v2_canon) {
        return Err(IcloudError::PathAliasingRejected);
    }
    Ok(())
}

fn assert_exact_coordinated_legacy_dir_path(
    container_root: &Path,
    canonical_container: &Path,
    expected_rel_path: &str,
    expected_target: &Path,
    coord_path: &Path,
) -> Result<(), IcloudError> {
    validate_legacy_reset_dir_rel_path(expected_rel_path)
        .map_err(|_| IcloudError::PathAliasingRejected)?;
    let (_, expected_rel) =
        strip_container_prefix(container_root, canonical_container, expected_target)?;
    let (_, coord_rel) = strip_container_prefix(container_root, canonical_container, coord_path)?;
    if coord_rel != expected_rel
        || coord_path.file_name().is_none()
        || coord_path.file_name() != expected_target.file_name()
    {
        return Err(IcloudError::PathAliasingRejected);
    }
    verify_no_symlinks_under_root(container_root, canonical_container, coord_path)?;
    let (Some(exp_parent), Some(coord_parent)) = (expected_target.parent(), coord_path.parent())
    else {
        return Err(IcloudError::PathAliasingRejected);
    };
    let exp_canon = fs::canonicalize(exp_parent).map_err(|e| sanitize_io_error(&e))?;
    let coord_canon = fs::canonicalize(coord_parent).map_err(|e| sanitize_io_error(&e))?;
    let docs_canon = canonical_container.join(ICLOUD_DOCUMENTS_SUBDIR);
    if coord_canon != exp_canon || coord_canon != docs_canon {
        return Err(IcloudError::PathAliasingRejected);
    }
    Ok(())
}

fn check_binding_guard_in_coord(
    binding_guard: Option<LegacyResetBindingGuard<'_>>,
) -> Result<(), IcloudError> {
    if let Some(guard) = binding_guard {
        guard().map_err(|e| match e {
            LegacyResetError::Icloud(ie) => ie,
            LegacyResetError::BindingInvalidated => IcloudError::Io {
                code: "legacy_reset_binding_invalidated".to_string(),
            },
            LegacyResetError::VerifiedLibraryMissing => IcloudError::Io {
                code: "legacy_reset_v2_missing".to_string(),
            },
            _ => IcloudError::PathAliasingRejected,
        })?;
    }
    Ok(())
}

fn check_required_v2_in_coord(
    container_root: &Path,
    required_v2: Option<&RequiredV2Presence>,
) -> Result<(), IcloudError> {
    if let Some(req) = required_v2 {
        let manifest_abs = container_root.join(&req.manifest_rel_path);
        match fs::symlink_metadata(&manifest_abs) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
            _ => {
                return Err(IcloudError::Io {
                    code: "legacy_reset_v2_missing".to_string(),
                });
            }
        }
    }
    Ok(())
}

fn map_coord_err_to_reset_err(err: IcloudError) -> LegacyResetError {
    match &err {
        IcloudError::Io { code } if code == "legacy_reset_binding_invalidated" => {
            LegacyResetError::BindingInvalidated
        }
        IcloudError::Io { code } if code == "legacy_reset_v2_missing" => {
            LegacyResetError::VerifiedLibraryMissing
        }
        _ => LegacyResetError::Icloud(err),
    }
}

/// Execute coordinated deletion of an already-revalidated `LegacyResetInventory`
/// and ALWAYS recheck the container afterward before reporting completion.
///
/// Never deletes anything outside the four legacy directories and `quill.db*`.
/// Stops immediately on cancellation, account change, binding/session pause,
/// verified v2 library disappearance, file identity drift, symlink detection,
/// or coordinator/I/O error, then performs a read-only post-scan so the caller
/// sees exact remaining counts.
#[allow(clippy::too_many_arguments)]
pub fn execute_scoped_legacy_reset<B: IcloudSystemBackend>(
    backend: &B,
    resolved: &ResolvedIcloudContainer,
    observed_token: &dyn OpaqueAccountToken,
    local_dir: Option<&Path>,
    cancel: &AtomicBool,
    expected_inventory: &LegacyResetInventory,
    required_v2: Option<&RequiredV2Presence>,
    binding_guard: Option<LegacyResetBindingGuard<'_>>,
    timeout: Duration,
) -> Result<LegacyResetExecutionOutcome, LegacyResetError> {
    if resolved.is_native() != backend.is_native_production_backend() {
        return Err(LegacyResetError::Icloud(IcloudError::ConsentRequired));
    }
    if !resolved.consent().has_provider_managed_disclosure() {
        return Err(LegacyResetError::Icloud(IcloudError::ConsentRequired));
    }
    check_operational(backend, observed_token, cancel)?;
    if let Some(guard) = binding_guard {
        guard()?;
    }
    let container_root = resolved.root();
    let canonical_container = validate_container_and_local_separation(container_root, local_dir)?;

    let attempted_files = expected_inventory.total_files();
    let mut removed_files = 0usize;
    let mut removed_directories = 0usize;
    let mut stop_error: Option<LegacyResetError> = None;
    let mut remaining_expected = build_membership_map(
        &expected_inventory.files,
        &expected_inventory.directories,
        &expected_inventory.finder_metadata_paths,
    );

    // 1. Delete every validated legacy file via `coordinate_write(..., for_deleting=true)`.
    //    Re-verify whole-scope lightweight membership, FileIdentity, active
    //    binding/session, and verified v2 manifest presence before EVERY step!
    for entry in &expected_inventory.files {
        if let Err(err) = check_operational(backend, observed_token, cancel) {
            stop_error = Some(err);
            break;
        }
        if let Some(guard) = binding_guard {
            if let Err(err) = guard() {
                stop_error = Some(err);
                break;
            }
        }
        match snapshot_legacy_membership(
            backend,
            container_root,
            &canonical_container,
            observed_token,
            cancel,
            required_v2,
        ) {
            Ok(live) if live == remaining_expected => {}
            Ok(_) => {
                stop_error = Some(LegacyResetError::DriftDetected);
                break;
            }
            Err(err) => {
                stop_error = Some(err);
                break;
            }
        }
        if let Err(err) = validate_legacy_reset_file_rel_path(&entry.on_disk_rel_path) {
            stop_error = Some(err);
            break;
        }
        let target_path = container_root.join(&entry.on_disk_rel_path);
        if let Err(err) =
            verify_no_symlinks_under_root(container_root, &canonical_container, &target_path)
        {
            stop_error = Some(LegacyResetError::Icloud(err));
            break;
        }

        let mut deleted_this = false;
        let coord_res = backend.coordinate_write(&target_path, true, &mut |coord_path| {
            check_operational(backend, observed_token, cancel).map_err(|e| match e {
                LegacyResetError::Icloud(ie) => ie,
                _ => IcloudError::PathAliasingRejected,
            })?;
            check_binding_guard_in_coord(binding_guard)?;
            check_required_v2_in_coord(container_root, required_v2)?;
            assert_exact_coordinated_legacy_file_path(
                container_root,
                &canonical_container,
                &entry.on_disk_rel_path,
                &target_path,
                coord_path,
                false,
            )?;
            match fs::symlink_metadata(coord_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(IcloudError::SymlinkRejected);
                    }
                    if !meta.is_file() {
                        return Err(IcloudError::PathAliasingRejected);
                    }
                    if let Some(expected_id) = entry.file_identity {
                        if file_identity_from_metadata(&meta) != expected_id {
                            return Err(IcloudError::Io {
                                code: "legacy_file_changed_before_delete".to_string(),
                            });
                        }
                    }
                    fs::remove_file(coord_path).map_err(|e| sanitize_io_error(&e))?;
                    deleted_this = true;
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(IcloudError::Io {
                    code: "legacy_file_missing_before_delete".to_string(),
                }),
                Err(e) => Err(sanitize_io_error(&e)),
            }
        });

        match coord_res {
            Ok(()) => {
                if deleted_this {
                    removed_files += 1;
                    remaining_expected.remove(&format!("F:{}", entry.on_disk_rel_path));
                }
            }
            Err(err) => {
                stop_error = Some(map_coord_err_to_reset_err(err));
                break;
            }
        }
    }

    // 2. Only if all legacy files succeeded, remove tracked Finder `.DS_Store`
    //    metadata inside legacy dirs and non-recursively remove the empty legacy dirs.
    if stop_error.is_none() {
        for meta_rel in &expected_inventory.finder_metadata_paths {
            if let Err(err) = check_operational(backend, observed_token, cancel) {
                stop_error = Some(err);
                break;
            }
            if let Some(guard) = binding_guard {
                if let Err(err) = guard() {
                    stop_error = Some(err);
                    break;
                }
            }
            match snapshot_legacy_membership(
                backend,
                container_root,
                &canonical_container,
                observed_token,
                cancel,
                required_v2,
            ) {
                Ok(live) if live == remaining_expected => {}
                Ok(_) => {
                    stop_error = Some(LegacyResetError::DriftDetected);
                    break;
                }
                Err(err) => {
                    stop_error = Some(err);
                    break;
                }
            }
            if let Err(err) = validate_finder_metadata_rel_path(meta_rel) {
                stop_error = Some(err);
                break;
            }
            let target_path = container_root.join(meta_rel);
            let coord_res = backend.coordinate_write(&target_path, true, &mut |coord_path| {
                check_operational(backend, observed_token, cancel).map_err(|e| match e {
                    LegacyResetError::Icloud(ie) => ie,
                    _ => IcloudError::PathAliasingRejected,
                })?;
                check_binding_guard_in_coord(binding_guard)?;
                check_required_v2_in_coord(container_root, required_v2)?;
                assert_exact_coordinated_legacy_file_path(
                    container_root,
                    &canonical_container,
                    meta_rel,
                    &target_path,
                    coord_path,
                    true,
                )?;
                match fs::symlink_metadata(coord_path) {
                    Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                        fs::remove_file(coord_path).map_err(|e| sanitize_io_error(&e))
                    }
                    Ok(_) => Err(IcloudError::SymlinkRejected),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(IcloudError::Io {
                        code: "legacy_file_missing_before_delete".to_string(),
                    }),
                    Err(e) => Err(sanitize_io_error(&e)),
                }
            });
            if let Err(err) = coord_res {
                stop_error = Some(map_coord_err_to_reset_err(err));
                break;
            }
            remaining_expected.remove(&format!("M:{meta_rel}"));
        }
    }

    if stop_error.is_none() {
        for dir_rel in &expected_inventory.directories {
            if let Err(err) = check_operational(backend, observed_token, cancel) {
                stop_error = Some(err);
                break;
            }
            if let Some(guard) = binding_guard {
                if let Err(err) = guard() {
                    stop_error = Some(err);
                    break;
                }
            }
            match snapshot_legacy_membership(
                backend,
                container_root,
                &canonical_container,
                observed_token,
                cancel,
                required_v2,
            ) {
                Ok(live) if live == remaining_expected => {}
                Ok(_) => {
                    stop_error = Some(LegacyResetError::DriftDetected);
                    break;
                }
                Err(err) => {
                    stop_error = Some(err);
                    break;
                }
            }
            if let Err(err) = validate_legacy_reset_dir_rel_path(dir_rel) {
                stop_error = Some(err);
                break;
            }
            let dir_path = container_root.join(dir_rel);
            if let Err(err) =
                verify_no_symlinks_under_root(container_root, &canonical_container, &dir_path)
            {
                stop_error = Some(LegacyResetError::Icloud(err));
                break;
            }
            let mut removed_this_dir = false;
            let coord_res = backend.coordinate_write(&dir_path, true, &mut |coord_path| {
                check_operational(backend, observed_token, cancel).map_err(|e| match e {
                    LegacyResetError::Icloud(ie) => ie,
                    _ => IcloudError::PathAliasingRejected,
                })?;
                check_binding_guard_in_coord(binding_guard)?;
                check_required_v2_in_coord(container_root, required_v2)?;
                assert_exact_coordinated_legacy_dir_path(
                    container_root,
                    &canonical_container,
                    dir_rel,
                    &dir_path,
                    coord_path,
                )?;
                match fs::symlink_metadata(coord_path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(IcloudError::SymlinkRejected);
                        }
                        if !meta.is_dir() {
                            return Err(IcloudError::PathAliasingRejected);
                        }
                        // Non-recursive `remove_dir` ONLY — naturally fails with
                        // `ENOTEMPTY` if a late file appeared right before rmdir!
                        fs::remove_dir(coord_path).map_err(|e| sanitize_io_error(&e))?;
                        removed_this_dir = true;
                        Ok(())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(IcloudError::Io {
                        code: "legacy_file_missing_before_delete".to_string(),
                    }),
                    Err(e) => Err(sanitize_io_error(&e)),
                }
            });
            match coord_res {
                Ok(()) => {
                    if removed_this_dir {
                        removed_directories += 1;
                        remaining_expected.remove(&format!("D:{dir_rel}"));
                    }
                }
                Err(err) => {
                    stop_error = Some(map_coord_err_to_reset_err(err));
                    break;
                }
            }
        }
    }

    // If the binding paused/epoch changed or verified v2 disappeared BEFORE a
    // single file or directory was removed, surface the error directly so the
    // controller restores pre-delete state instead of falsely recording partial
    // deletion.
    if removed_files == 0
        && removed_directories == 0
        && matches!(
            stop_error,
            Some(LegacyResetError::BindingInvalidated | LegacyResetError::VerifiedLibraryMissing)
        )
    {
        return Err(stop_error.unwrap());
    }

    // 3. Mandatory post-deletion recheck before ever claiming success!
    let post_scan = scan_legacy_reset_inventory(
        backend,
        resolved,
        observed_token,
        local_dir,
        cancel,
        timeout,
    );

    match (stop_error, post_scan) {
        (None, Ok(post)) if post.is_empty() => Ok(LegacyResetExecutionOutcome::VerifiedComplete {
            removed_files,
            removed_directories,
        }),
        (err_opt, Ok(post)) => {
            let error_code = err_opt
                .as_ref()
                .map(|e| e.error_code().to_string())
                .unwrap_or_else(|| "legacy_reset_incomplete".to_string());
            let remaining_files = post.total_files();
            let remaining_directories = post.directory_count();
            Ok(LegacyResetExecutionOutcome::Incomplete {
                attempted_files,
                removed_files,
                remaining_files,
                remaining_directories,
                post_inventory: Some(post),
                error_code,
            })
        }
        (err_opt, Err(post_err)) => {
            let error_code = err_opt
                .as_ref()
                .unwrap_or(&post_err)
                .error_code()
                .to_string();
            let remaining_files = attempted_files.saturating_sub(removed_files);
            let remaining_directories = expected_inventory
                .directory_count()
                .saturating_sub(removed_directories);
            Ok(LegacyResetExecutionOutcome::Incomplete {
                attempted_files,
                removed_files,
                remaining_files,
                remaining_directories,
                post_inventory: None,
                error_code,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::format::PROVIDER_MANAGED_DISCLOSURE_ID;
    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::icloud::{resolve_icloud_container, IcloudConsent};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn make_resolved(
        backend: &crate::sync::icloud::simulated_backend::InjectedIcloudBackend,
        writable: bool,
    ) -> ResolvedIcloudContainer {
        let consent = if writable {
            IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap()
        } else {
            IcloudConsent::read_only_discovery()
        };
        resolve_icloud_container(backend, false, &consent, Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn path_validators_reject_v2_unrelated_traversal_hidden_and_nested() {
        // Allowed owned legacy files
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/books/a.epub").unwrap(),
            LegacyResetFileCategory::Books
        );
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/books/.a.epub.icloud").unwrap(),
            LegacyResetFileCategory::Books
        );
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/covers/c1.jpg").unwrap(),
            LegacyResetFileCategory::Covers
        );
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/logs/dev1.jsonl").unwrap(),
            LegacyResetFileCategory::Records
        );
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/devices/dev1.json").unwrap(),
            LegacyResetFileCategory::Records
        );
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/quill.db").unwrap(),
            LegacyResetFileCategory::Records
        );
        assert_eq!(
            validate_legacy_reset_file_rel_path("Documents/.quill.db-wal.icloud").unwrap(),
            LegacyResetFileCategory::Records
        );

        // Forbidden paths
        for bad in [
            "",
            "Documents",
            "Documents/",
            "Documents/v2",
            "Documents/v2/libraries/default/manifest.json",
            "Documents/unrelated.txt",
            "Documents/notes/todo.md",
            "Documents/books/../v2/x",
            "Documents/books/nested/a.epub",
            "Documents/books/.hidden",
            "Documents/books/..icloud",
            "outside/books/a.epub",
            "/Documents/books/a.epub",
            "Documents/books\\a.epub",
        ] {
            assert!(
                validate_legacy_reset_file_rel_path(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }

        // Allowed vs forbidden legacy directories
        for ok_dir in [
            "Documents/books",
            "Documents/covers",
            "Documents/logs",
            "Documents/devices",
        ] {
            assert!(validate_legacy_reset_dir_rel_path(ok_dir).is_ok());
        }
        for bad_dir in [
            "Documents",
            "Documents/v2",
            "Documents/v2/libraries",
            "Documents/books/nested",
            "Documents/personal",
            "",
        ] {
            assert!(validate_legacy_reset_dir_rel_path(bad_dir).is_err());
        }
    }

    #[test]
    fn scan_and_execute_deletes_all_legacy_including_unreadable_and_placeholders_and_preserves_protected_paths()
    {
        let tmp = TempDir::new().unwrap();
        let container_root = tmp.path().join("icloud-container");
        let local_dir = tmp.path().join("local-library");
        fs::create_dir_all(&local_dir).unwrap();
        fs::write(local_dir.join("local-keep.txt"), b"local intact").unwrap();

        let shared = SharedSimulatedIcloudContainer::new(container_root.clone()).unwrap();
        let acct = SimulatedAccountToken::new("acct-reset-1", 1);
        let backend = shared.device_backend(Some(acct.clone()));

        let docs = container_root.join("Documents");
        fs::create_dir_all(docs.join("books")).unwrap();
        fs::create_dir_all(docs.join("covers")).unwrap();
        fs::create_dir_all(docs.join("logs")).unwrap();
        fs::create_dir_all(docs.join("devices")).unwrap();
        fs::create_dir_all(docs.join("v2/libraries/default/blobs")).unwrap();
        fs::create_dir_all(docs.join("PersonalFolder")).unwrap();

        // Protected files outside legacy scope
        fs::write(container_root.join("root-keep.txt"), b"root").unwrap();
        fs::write(docs.join("unrelated.txt"), b"unrelated").unwrap();
        fs::write(docs.join("PersonalFolder/keep.pdf"), b"personal").unwrap();
        fs::write(
            docs.join("v2/libraries/default/blobs/v2-blob.bin"),
            b"new-v2-content",
        )
        .unwrap();

        // Legacy files: valid, corrupt/unreadable, incompatible schema, evicted placeholder,
        // old DB files, plus Finder .DS_Store inside legacy dir
        fs::write(docs.join("books/corrupt.epub"), b"not-a-zip-at-all").unwrap();
        fs::write(docs.join("books/.evicted-book.epub.icloud"), b"placeholder").unwrap();
        fs::write(docs.join("covers/bad-cover.png"), b"not-a-png").unwrap();
        fs::write(docs.join("logs/broken.jsonl"), b"{not valid json\n").unwrap();
        fs::write(
            docs.join("logs/future.snapshot.json"),
            br#"{"v":99,"snapshot_id":"s","generated_at":1,"device":"d","state":{}}"#,
        )
        .unwrap();
        fs::write(docs.join("devices/dev1.json"), b"corrupt-device").unwrap();
        fs::write(docs.join("quill.db"), b"not-sqlite-header").unwrap();
        fs::write(docs.join("quill.db-wal"), b"bad-wal").unwrap();
        fs::write(docs.join("books/.DS_Store"), b"finder").unwrap();

        let resolved_ro = make_resolved(&backend, false);
        let cancel = AtomicBool::new(false);
        let inv = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved_ro,
            &acct,
            Some(&local_dir),
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();

        assert_eq!(inv.total_files(), 8);
        assert_eq!(inv.book_files, 2);
        assert_eq!(inv.cover_files, 1);
        assert_eq!(inv.record_files, 5);
        assert_eq!(inv.placeholder_files, 1);
        assert_eq!(inv.unreadable_files, 7); // all 7 materialized files are unreadable/incompatible
        assert_eq!(inv.directory_count(), 4);
        assert_eq!(inv.finder_metadata_paths, vec!["Documents/books/.DS_Store"]);
        assert!(
            backend.download_requests().is_empty(),
            "scan must NEVER trigger start_downloading on evicted placeholders"
        );

        // Read-only resolved container MUST refuse deletion!
        let ro_err = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved_ro,
            &acct,
            Some(&local_dir),
            &cancel,
            &inv,
            None,
            None,
            Duration::from_secs(5),
        )
        .expect_err("read-only consent must be rejected for deletion");
        assert_eq!(ro_err, LegacyResetError::Icloud(IcloudError::ConsentRequired));

        // Writable resolved container executes full scoped deletion and verifies absence.
        let resolved_rw = make_resolved(&backend, true);
        let outcome = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved_rw,
            &acct,
            Some(&local_dir),
            &cancel,
            &inv,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            outcome,
            LegacyResetExecutionOutcome::VerifiedComplete {
                removed_files: 8,
                removed_directories: 4,
            }
        );

        // All legacy directories and root DB files are gone.
        for gone in [
            "books",
            "covers",
            "logs",
            "devices",
            "quill.db",
            "quill.db-wal",
        ] {
            assert!(!docs.join(gone).exists(), "{gone} should be deleted");
        }
        // Container root, Documents/, v2/**, unrelated files/folders, and local library intact.
        assert!(container_root.join("root-keep.txt").is_file());
        assert!(docs.is_dir());
        assert_eq!(fs::read(docs.join("unrelated.txt")).unwrap(), b"unrelated");
        assert_eq!(
            fs::read(docs.join("PersonalFolder/keep.pdf")).unwrap(),
            b"personal"
        );
        assert_eq!(
            fs::read(docs.join("v2/libraries/default/blobs/v2-blob.bin")).unwrap(),
            b"new-v2-content"
        );
        assert_eq!(
            fs::read(local_dir.join("local-keep.txt")).unwrap(),
            b"local intact"
        );
        assert!(backend.download_requests().is_empty());
    }

    #[test]
    fn scan_fails_closed_on_incomplete_listing_uncertain_ownership_symlinks_and_aliasing() {
        let tmp = TempDir::new().unwrap();
        let container_root = tmp.path().join("icloud-container");
        let shared = SharedSimulatedIcloudContainer::new(container_root.clone()).unwrap();
        let acct = SimulatedAccountToken::new("acct-unsafe", 1);
        let backend = shared.device_backend(Some(acct.clone()));
        let docs = container_root.join("Documents");
        fs::create_dir_all(docs.join("books")).unwrap();
        fs::write(docs.join("books/b.epub"), b"bad").unwrap();
        let resolved = make_resolved(&backend, false);
        let cancel = AtomicBool::new(false);

        // 1. Incomplete listing fails closed
        backend.set_listing_complete(false);
        let err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err, LegacyResetError::IncompleteDiscovery);
        backend.set_listing_complete(true);

        // 2. Local directory aliasing container fails closed
        let err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            Some(&docs),
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.error_code(), "unsafe_legacy_path");

        // 3. Nested subdirectory inside legacy dir fails closed (uncertain ownership)
        fs::create_dir_all(docs.join("books/subfolder")).unwrap();
        fs::write(docs.join("books/subfolder/x.epub"), b"x").unwrap();
        let err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.error_code(), "uncertain_legacy_ownership");
        fs::remove_dir_all(docs.join("books/subfolder")).unwrap();

        // 4. Unknown hidden dotfile inside legacy dir fails closed
        fs::write(docs.join("books/.secret-user-file"), b"secret").unwrap();
        let err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.error_code(), "uncertain_legacy_ownership");
        fs::remove_file(docs.join("books/.secret-user-file")).unwrap();

        // 5. Directory placeholder `.covers.icloud` fails closed
        fs::write(docs.join(".covers.icloud"), b"dir-placeholder").unwrap();
        let err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.error_code(), "uncertain_legacy_ownership");
        fs::remove_file(docs.join(".covers.icloud")).unwrap();

        // 6. Symlink inside legacy dir fails closed without following
        #[cfg(unix)]
        {
            let target = tmp.path().join("outside-target.txt");
            fs::write(&target, b"do-not-delete").unwrap();
            std::os::unix::fs::symlink(&target, docs.join("books/link.epub")).unwrap();
            let err = scan_legacy_reset_inventory(
                backend.as_ref(),
                &resolved,
                &acct,
                None,
                &cancel,
                Duration::from_secs(5),
            )
            .unwrap_err();
            assert_eq!(err.error_code(), "unsafe_legacy_path");
            assert!(target.is_file());
            fs::remove_file(docs.join("books/link.epub")).unwrap();
        }
    }

    #[test]
    fn execute_stops_and_reports_incomplete_on_error_late_change_rmdir_race_account_swap_and_cancel()
    {
        let tmp = TempDir::new().unwrap();
        let container_root = tmp.path().join("icloud-container");
        let shared = SharedSimulatedIcloudContainer::new(container_root.clone()).unwrap();
        let acct = SimulatedAccountToken::new("acct-partial", 1);
        let backend = shared.device_backend(Some(acct.clone()));
        let docs = container_root.join("Documents");
        fs::create_dir_all(docs.join("books")).unwrap();
        fs::create_dir_all(docs.join("logs")).unwrap();
        fs::write(docs.join("books/01.epub"), b"one").unwrap();
        fs::write(docs.join("books/02.epub"), b"two").unwrap();
        fs::write(docs.join("logs/03.jsonl"), b"three").unwrap();

        let resolved = make_resolved(&backend, true);
        let cancel = AtomicBool::new(false);
        let inv = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(inv.total_files(), 3);

        // Case A: Coordinator failure on the 2nd write stops immediately and reports exact remaining.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let backend_c = Arc::clone(&backend);
        backend.set_coord_write_hook(Some(Arc::new(move |_path| {
            if calls_c.fetch_add(1, Ordering::SeqCst) == 0 {
                backend_c.fail_next_coordinator_write(IcloudError::Offline);
            }
            None
        })));
        let outcome = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        backend.set_coord_write_hook(None);
        match outcome {
            LegacyResetExecutionOutcome::Incomplete {
                removed_files,
                remaining_files,
                error_code,
                ..
            } => {
                assert_eq!(removed_files, 1);
                assert_eq!(remaining_files, 2);
                assert_eq!(error_code, "offline");
            }
            other => panic!("expected Incomplete, got {other:?}"),
        }

        // Case B: Late file appears inside `Documents/books` right before rmdir -> rmdir fails
        // non-recursively and post-scan reports Incomplete with the newly arrived file intact!
        let inv2 = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(inv2.total_files(), 2);
        let docs_for_hook = docs.clone();
        let injected = Arc::new(AtomicBool::new(false));
        let injected_c = Arc::clone(&injected);
        backend.set_coord_write_hook(Some(Arc::new(move |path| {
            if path == docs_for_hook.join("books")
                && !injected_c.swap(true, Ordering::SeqCst)
            {
                fs::write(docs_for_hook.join("books/late.epub"), b"from-old-client").unwrap();
            }
            None
        })));
        let outcome2 = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv2,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        backend.set_coord_write_hook(None);
        match outcome2 {
            LegacyResetExecutionOutcome::Incomplete {
                removed_files,
                remaining_files,
                remaining_directories,
                ..
            } => {
                assert_eq!(removed_files, 2);
                assert_eq!(remaining_files, 1);
                assert!(remaining_directories >= 1);
            }
            other => panic!("expected Incomplete on late file before rmdir, got {other:?}"),
        }
        assert!(docs.join("books/late.epub").is_file());

        // Case C: Account switch mid-delete stops before deleting remaining file!
        let inv3 = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        backend.set_account(Some(SimulatedAccountToken::new("acct-other", 2)));
        let err = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv3,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.error_code(), "account_mismatch");
        assert!(docs.join("books/late.epub").is_file());
    }

    #[test]
    fn scan_and_execute_catch_mid_scan_drift_mid_delete_sibling_vanished_target_ds_store_account_swap_and_v2_placeholders()
    {
        let tmp = TempDir::new().unwrap();
        let container_root = tmp.path().join("icloud-container");
        let shared = SharedSimulatedIcloudContainer::new(container_root.clone()).unwrap();
        let acct = SimulatedAccountToken::new("acct-drift", 1);
        let backend = shared.device_backend(Some(acct.clone()));
        let docs = container_root.join("Documents");
        fs::create_dir_all(docs.join("books")).unwrap();
        fs::create_dir_all(docs.join("logs")).unwrap();
        fs::write(docs.join("books/01.epub"), b"one").unwrap();
        fs::write(docs.join("books/02.epub"), b"two").unwrap();
        fs::write(docs.join("books/03.epub"), b"three").unwrap();
        fs::write(docs.join("logs/04.jsonl"), b"four").unwrap();

        let resolved = make_resolved(&backend, true);
        let cancel = AtomicBool::new(false);

        // 1. Mid-scan drift: a new legacy file arrives while `scan_legacy_reset_inventory`
        //    is hashing candidates -> post-hash membership verification MUST return DriftDetected!
        let docs_scan = docs.clone();
        let scan_calls = Arc::new(AtomicUsize::new(0));
        let scan_calls_c = Arc::clone(&scan_calls);
        backend.set_account_token_hook(Some(Arc::new(move || {
            // Calls 1 & 2 are pre-list & post-list; call 3 is inside the file hashing loop!
            if scan_calls_c.fetch_add(1, Ordering::SeqCst) == 2 {
                fs::write(docs_scan.join("logs/mid-scan.jsonl"), b"mid-scan").unwrap();
            }
        })));
        let scan_err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        backend.set_account_token_hook(None);
        assert_eq!(scan_err, LegacyResetError::DriftDetected);
        assert_eq!(scan_err.error_code(), "legacy_files_changed");
        fs::remove_file(docs.join("logs/mid-scan.jsonl")).unwrap();

        // 2. Mid-delete new sibling: while deleting file 1 of 4, a new legacy log file arrives ->
        //    MUST stop immediately before deleting files 2, 3, 4 (all 3 reviewed files + new file
        //    remain intact on disk) and report `legacy_files_changed`!
        let inv = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(inv.total_files(), 4);

        let docs_mid = docs.clone();
        let injected_mid = Arc::new(AtomicBool::new(false));
        let injected_mid_c = Arc::clone(&injected_mid);
        backend.set_coord_write_hook(Some(Arc::new(move |_path| {
            if !injected_mid_c.swap(true, Ordering::SeqCst) {
                fs::write(docs_mid.join("logs/arrived-mid-delete.jsonl"), b"late").unwrap();
            }
            None
        })));
        let mid_outcome = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        backend.set_coord_write_hook(None);
        match mid_outcome {
            LegacyResetExecutionOutcome::Incomplete {
                removed_files,
                remaining_files,
                error_code,
                ..
            } => {
                assert_eq!(removed_files, 1);
                assert_eq!(remaining_files, 4);
                assert_eq!(error_code, "legacy_files_changed");
            }
            other => panic!("expected Incomplete on mid-delete sibling, got {other:?}"),
        }
        assert!(!docs.join("books/01.epub").exists());
        assert!(docs.join("books/02.epub").is_file());
        assert!(docs.join("books/03.epub").is_file());
        assert!(docs.join("logs/04.jsonl").is_file());
        assert!(docs.join("logs/arrived-mid-delete.jsonl").is_file());

        // 3. Vanished target right before unlink -> MUST NOT silently succeed; reports
        //    `Incomplete` with `error_code == "legacy_files_changed"`!
        let inv_vanish = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        let vanished = Arc::new(AtomicBool::new(false));
        let vanished_c = Arc::clone(&vanished);
        backend.set_coord_write_hook(Some(Arc::new(move |path| {
            if !vanished_c.swap(true, Ordering::SeqCst) {
                let _ = fs::remove_file(path);
            }
            None
        })));
        let vanish_outcome = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv_vanish,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        backend.set_coord_write_hook(None);
        match vanish_outcome {
            LegacyResetExecutionOutcome::Incomplete {
                removed_files,
                remaining_files,
                error_code,
                ..
            } => {
                assert_eq!(removed_files, 0);
                assert_eq!(remaining_files, 3);
                assert_eq!(error_code, "legacy_files_changed");
            }
            other => panic!("expected Incomplete on vanished target, got {other:?}"),
        }
        assert!(docs.join("books/03.epub").is_file());

        // 4. `.DS_Store` coordinated unlink checks live account inside `coordinate_write`!
        fs::write(docs.join("books/.DS_Store"), b"finder").unwrap();
        let inv_ds = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        let backend_ds = Arc::clone(&backend);
        backend.set_coord_write_hook(Some(Arc::new(move |path| {
            if path.file_name().and_then(|n| n.to_str()) == Some(".DS_Store") {
                backend_ds.set_account(Some(SimulatedAccountToken::new("acct-swapped", 2)));
            }
            None
        })));
        let ds_outcome = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv_ds,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        backend.set_coord_write_hook(None);
        match ds_outcome {
            LegacyResetExecutionOutcome::Incomplete { error_code, .. } => {
                assert_eq!(error_code, "account_mismatch");
            }
            other => panic!("expected Incomplete(account_mismatch) on .DS_Store swap, got {other:?}"),
        }
        assert!(
            docs.join("books/.DS_Store").is_file(),
            ".DS_Store MUST NOT be unlinked after account swap inside coordinate_write"
        );
        backend.set_account(Some(acct.clone()));

        // 5. Evicted `.v2.icloud` and `v2/.libraries.icloud` placeholders fail closed!
        fs::write(docs.join(".v2.icloud"), b"evicted-v2").unwrap();
        let v2_ph_err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(v2_ph_err, LegacyResetError::IncompleteDiscovery);
        fs::remove_file(docs.join(".v2.icloud")).unwrap();

        fs::create_dir_all(docs.join("v2")).unwrap();
        fs::write(docs.join("v2/.libraries.icloud"), b"evicted-libs").unwrap();
        let libs_ph_err = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(libs_ph_err, LegacyResetError::IncompleteDiscovery);
        fs::remove_file(docs.join("v2/.libraries.icloud")).unwrap();

        // 6. RequiredV2Presence checked during per-step `snapshot_legacy_membership`:
        //    removing the verified v2 manifest between step 1 and step 2 stops BEFORE step 2!
        let v2_manifest_rel =
            "Documents/v2/libraries/default/writers/w1/manifests/gen-0000000000000001.json";
        let v2_manifest_abs = container_root.join(v2_manifest_rel);
        fs::create_dir_all(v2_manifest_abs.parent().unwrap()).unwrap();
        fs::write(&v2_manifest_abs, b"{}").unwrap();
        let req_v2 = RequiredV2Presence {
            library_id: "default".to_string(),
            manifest_rel_path: v2_manifest_rel.to_string(),
        };
        // Re-seed two clean legacy files.
        fs::write(docs.join("books/v2check-1.epub"), b"one").unwrap();
        fs::write(docs.join("books/v2check-2.epub"), b"two").unwrap();
        let inv_v2 = scan_legacy_reset_inventory(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(inv_v2.total_files() >= 2);
        // Remove the v2 manifest right BEFORE file #1 -> zero unlinks, returns Err(VerifiedLibraryMissing)!
        fs::remove_file(&v2_manifest_abs).unwrap();
        let pre_v2_err = execute_scoped_legacy_reset(
            backend.as_ref(),
            &resolved,
            &acct,
            None,
            &cancel,
            &inv_v2,
            Some(&req_v2),
            None,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(pre_v2_err, LegacyResetError::VerifiedLibraryMissing);
        assert!(docs.join("books/v2check-1.epub").is_file());
        assert!(docs.join("books/v2check-2.epub").is_file());
    }
}
