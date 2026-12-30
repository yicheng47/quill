//! Isolated, opt-in synthetic local iCloud test harness for macOS QA (#370 M5b).
//!
//! Compiled ONLY when the non-default `sync-local-test-backend` Cargo feature
//! is explicitly enabled on macOS (`#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]`).
//!
//! Security & isolation guarantees:
//! - Never compiled into ordinary releases, nightlies, default `make dev`,
//!   CI builds, or Windows builds.
//! - Refuses `!is_dev`, refuses non-macOS, refuses paths under real
//!   `Mobile Documents` or installed `com.wycstudios.quill`, and refuses any
//!   symlink component.
//! - Uses ZERO environment variables, ZERO URL parameters, ZERO renderer flags,
//!   and ZERO arbitrary path arguments: reads strictly from the fixed validated
//!   sibling directory `<parent-of-dev-local-dir>/com.wycstudios.quill-dev-sync-harness/`
//!   (outside the active `com.wycstudios.quill-dev` library so legacy copy-back
//!   and migration never alias the active library!) with explicit synthetic
//!   marker `"quill-m5b-synthetic-icloud-v1"` and fixed container directory
//!   `container`.
//! - Never calls ANY native Apple iCloud/ubiquity API.
//! - Appends structured JSONL audit records to `audit.jsonl` inside the sibling
//!   harness directory for every backend operation so QA can independently
//!   prove zero premature or redirected writes.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::sync::icloud::{
    file_identity_from_metadata, icloud_placeholder_path, is_icloud_placeholder_name,
    normalize_placeholder_relative_path, sanitize_detail, sanitize_io_error, DownloadAvailability,
    IcloudConsent, IcloudError, IcloudObserverHandle, IcloudSystemBackend,
    IcloudTransferErrorKind, ListedContainerEntry, ListingResult, OpaqueAccountToken,
    UbiquitousItemState, ICLOUD_DOCUMENTS_SUBDIR,
};
use crate::sync::icloud_probe::is_off_main_thread;

pub const SYNTHETIC_HARNESS_DIR_NAME: &str = "com.wycstudios.quill-dev-sync-harness";
pub const SYNTHETIC_HARNESS_CONFIG_FILE: &str = "harness.json";
pub const SYNTHETIC_HARNESS_CONTAINER_DIR: &str = "container";
pub const SYNTHETIC_HARNESS_AUDIT_FILE: &str = "audit.jsonl";
pub const SYNTHETIC_HARNESS_MARKER: &str = "quill-m5b-synthetic-icloud-v1";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyntheticHarnessConfig {
    pub marker: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub auto_confirm_uploads: bool,
    #[serde(default)]
    pub auto_materialize_on_download: bool,
    #[serde(default = "default_listing_complete")]
    pub listing_complete: bool,
    #[serde(default)]
    pub container_unavailable: bool,
    #[serde(default)]
    pub offline: bool,
    #[serde(default)]
    pub quota_exceeded: bool,
    #[serde(default)]
    pub available_disk_bytes: Option<u64>,
    #[serde(default)]
    pub evicted_paths: Vec<String>,
    #[serde(default)]
    pub confirmed_paths: Vec<String>,
    #[serde(default)]
    pub uploading_error_paths: BTreeMap<String, String>,
    #[serde(default)]
    pub downloading_error_paths: BTreeMap<String, String>,
    #[serde(default)]
    pub delete_error_paths: BTreeMap<String, String>,
}

fn default_listing_complete() -> bool {
    true
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditRecord<'a> {
    ts_ms: i64,
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    rel_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only_consent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_writes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    for_deleting: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<&'a str>,
    outcome: &'a str,
}

#[derive(Clone)]
struct SyntheticHarnessToken {
    account_id: String,
    nonce: u64,
}

impl fmt::Debug for SyntheticHarnessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SyntheticHarnessToken(<redacted>)")
    }
}

impl OpaqueAccountToken for SyntheticHarnessToken {
    fn token_equals(&self, other: &dyn OpaqueAccountToken) -> bool {
        other
            .as_any()
            .downcast_ref::<SyntheticHarnessToken>()
            .is_some_and(|o| o.account_id == self.account_id)
    }

    fn archive_bytes(&self) -> Result<Vec<u8>, IcloudError> {
        Ok(format!("qa-synth-token:{}:{}", self.account_id, self.nonce).into_bytes())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct RuntimeHarnessState {
    allow_writes: Option<bool>,
    materialized_paths: BTreeSet<String>,
    downloading_paths: BTreeSet<String>,
    uploaded_paths: BTreeSet<String>,
    nonce: u64,
}

pub struct SyntheticQaIcloudBackend {
    harness_dir: PathBuf,
    config_path: PathBuf,
    container_root: PathBuf,
    audit_path: PathBuf,
    audit_lock: Mutex<()>,
    state: Mutex<RuntimeHarnessState>,
}

impl SyntheticQaIcloudBackend {
    /// Detect and validate the fixed sibling harness directory
    /// `<parent-of-local-dir>/com.wycstudios.quill-dev-sync-harness/harness.json`.
    /// Fails closed (`None`) unless:
    /// - `is_dev == true`,
    /// - `local_dir` is NOT real `Mobile Documents` and NOT installed `com.wycstudios.quill`,
    /// - the sibling harness dir, `harness.json`, and `container` are symlink-free,
    /// - `container` does NOT alias or nest inside `local_dir` (and vice versa),
    /// - `harness.json` parses cleanly with exact marker `SYNTHETIC_HARNESS_MARKER`.
    pub fn try_load(local_dir: &Path, is_dev: bool) -> Option<Arc<Self>> {
        if !is_dev {
            return None;
        }
        let canon_local = fs::canonicalize(local_dir).ok()?;
        let local_str = canon_local.to_string_lossy();
        if local_str.contains("Mobile Documents")
            || local_str.ends_with("/com.wycstudios.quill")
            || local_str.ends_with("\\com.wycstudios.quill")
        {
            return None;
        }
        let parent_dir = local_dir.parent()?;
        let canon_parent = fs::canonicalize(parent_dir).ok()?;
        if canon_parent.to_string_lossy().contains("Mobile Documents") {
            return None;
        }

        let harness_dir = parent_dir.join(SYNTHETIC_HARNESS_DIR_NAME);
        let dir_meta = fs::symlink_metadata(&harness_dir).ok()?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return None;
        }
        let canon_harness = fs::canonicalize(&harness_dir).ok()?;
        if !canon_harness.starts_with(&canon_parent)
            || canon_harness.starts_with(&canon_local)
            || canon_local.starts_with(&canon_harness)
            || canon_harness.to_string_lossy().contains("Mobile Documents")
        {
            return None;
        }

        let config_path = harness_dir.join(SYNTHETIC_HARNESS_CONFIG_FILE);
        let cfg_meta = fs::symlink_metadata(&config_path).ok()?;
        if cfg_meta.file_type().is_symlink() || !cfg_meta.is_file() {
            return None;
        }

        let cfg_bytes = fs::read(&config_path).ok()?;
        let cfg: SyntheticHarnessConfig = serde_json::from_slice(&cfg_bytes).ok()?;
        if cfg.marker != SYNTHETIC_HARNESS_MARKER {
            return None;
        }

        let container_root = harness_dir.join(SYNTHETIC_HARNESS_CONTAINER_DIR);
        match fs::symlink_metadata(&container_root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
            }
            Err(_) => {
                return None;
            }
        }
        let canon_container = fs::canonicalize(&container_root).ok()?;
        if !canon_container.starts_with(&canon_harness)
            || canon_container.starts_with(&canon_local)
            || canon_local.starts_with(&canon_container)
        {
            return None;
        }

        let audit_path = harness_dir.join(SYNTHETIC_HARNESS_AUDIT_FILE);
        if let Ok(meta) = fs::symlink_metadata(&audit_path) {
            if meta.file_type().is_symlink() {
                return None;
            }
        }

        Some(Arc::new(Self {
            harness_dir,
            config_path,
            container_root,
            audit_path,
            audit_lock: Mutex::new(()),
            state: Mutex::new(RuntimeHarnessState {
                allow_writes: None,
                materialized_paths: BTreeSet::new(),
                downloading_paths: BTreeSet::new(),
                uploaded_paths: BTreeSet::new(),
                nonce: 1,
            }),
        }))
    }

    pub fn harness_dir(&self) -> &Path {
        &self.harness_dir
    }

    fn read_config(&self) -> Result<SyntheticHarnessConfig, IcloudError> {
        let meta = fs::symlink_metadata(&self.config_path)
            .map_err(|_| IcloudError::ContainerUnavailable)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(IcloudError::SymlinkRejected);
        }
        let bytes = fs::read(&self.config_path).map_err(|e| sanitize_io_error(&e))?;
        let cfg: SyntheticHarnessConfig =
            serde_json::from_slice(&bytes).map_err(|_| IcloudError::ContainerUnavailable)?;
        if cfg.marker != SYNTHETIC_HARNESS_MARKER {
            return Err(IcloudError::ContainerUnavailable);
        }
        Ok(cfg)
    }

    fn record_audit(&self, rec: AuditRecord<'_>) {
        let _guard = self.audit_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(line) = serde_json::to_string(&rec) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.audit_path)
            {
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
        }
    }

    fn rel_from_container(&self, path: &Path) -> Result<String, IcloudError> {
        let rel = path
            .strip_prefix(&self.container_root)
            .map_err(|_| IcloudError::PathAliasingRejected)?;
        let raw = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        Ok(normalize_placeholder_relative_path(&raw))
    }

    fn parse_transfer_error(raw: &str) -> (IcloudTransferErrorKind, String) {
        let kind = match raw.to_ascii_lowercase().as_str() {
            "quota_exceeded" => IcloudTransferErrorKind::QuotaExceeded,
            "offline" => IcloudTransferErrorKind::Offline,
            "low_disk_space" => IcloudTransferErrorKind::LowDiskSpace,
            "permission_denied" => IcloudTransferErrorKind::PermissionDenied,
            "coordinator_failed" => IcloudTransferErrorKind::CoordinatorFailed,
            "cancelled" => IcloudTransferErrorKind::Cancelled,
            _ => IcloudTransferErrorKind::Transient,
        };
        (kind, sanitize_detail(raw))
    }

    fn is_path_evicted(&self, cfg: &SyntheticHarnessConfig, rel: &str) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.materialized_paths.contains(rel) {
            return false;
        }
        cfg.evicted_paths.iter().any(|p| p == rel)
    }

    fn is_path_uploaded(&self, cfg: &SyntheticHarnessConfig, rel: &str) -> bool {
        if cfg.offline || cfg.quota_exceeded || cfg.uploading_error_paths.contains_key(rel) {
            return false;
        }
        if cfg.auto_confirm_uploads {
            return true;
        }
        if cfg.confirmed_paths.iter().any(|p| p == rel) {
            return true;
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .uploaded_paths
            .contains(rel)
    }
}

struct SyntheticHarnessObserverHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl IcloudObserverHandle for SyntheticHarnessObserverHandle {
    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut guard) = self.thread.lock() {
            if let Some(h) = guard.take() {
                let _ = h.join();
            }
        }
    }

    fn stop_bounded(&self, _timeout: Duration) -> bool {
        self.stop();
        true
    }
}

impl Drop for SyntheticHarnessObserverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl IcloudSystemBackend for SyntheticQaIcloudBackend {
    fn is_native_production_backend(&self) -> bool {
        false
    }

    fn resolve_container_root(
        &self,
        is_dev: bool,
        consent: &IcloudConsent,
        _timeout: Duration,
    ) -> Result<PathBuf, IcloudError> {
        let now = chrono::Utc::now().timestamp_millis();
        if !is_dev {
            self.record_audit(AuditRecord {
                ts_ms: now,
                op: "resolve_container_root",
                rel_path: None,
                read_only_consent: Some(consent.is_read_only()),
                allow_writes: None,
                for_deleting: None,
                account_id: None,
                outcome: "refused_non_dev",
            });
            return Err(IcloudError::RefusedUnbundled);
        }
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        if !consent.is_read_only() && !consent.has_provider_managed_disclosure() {
            self.record_audit(AuditRecord {
                ts_ms: now,
                op: "resolve_container_root",
                rel_path: None,
                read_only_consent: Some(consent.is_read_only()),
                allow_writes: Some(false),
                for_deleting: None,
                account_id: None,
                outcome: "disclosure_not_acknowledged",
            });
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        let cfg = self.read_config()?;
        if cfg.container_unavailable {
            self.record_audit(AuditRecord {
                ts_ms: now,
                op: "resolve_container_root",
                rel_path: None,
                read_only_consent: Some(consent.is_read_only()),
                allow_writes: Some(consent.has_provider_managed_disclosure()),
                for_deleting: None,
                account_id: cfg.account_id.as_deref(),
                outcome: "container_unavailable",
            });
            return Err(IcloudError::ContainerUnavailable);
        }
        if cfg.offline {
            self.record_audit(AuditRecord {
                ts_ms: now,
                op: "resolve_container_root",
                rel_path: None,
                read_only_consent: Some(consent.is_read_only()),
                allow_writes: Some(consent.has_provider_managed_disclosure()),
                for_deleting: None,
                account_id: cfg.account_id.as_deref(),
                outcome: "offline",
            });
            return Err(IcloudError::Offline);
        }

        let allow_writes = consent.has_provider_managed_disclosure();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.allow_writes = Some(allow_writes);
        }
        self.record_audit(AuditRecord {
            ts_ms: now,
            op: "resolve_container_root",
            rel_path: None,
            read_only_consent: Some(consent.is_read_only()),
            allow_writes: Some(allow_writes),
            for_deleting: None,
            account_id: cfg.account_id.as_deref(),
            outcome: "ok",
        });
        Ok(self.container_root.clone())
    }

    fn current_account_token(&self) -> Result<Option<Arc<dyn OpaqueAccountToken>>, IcloudError> {
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        let cfg = self.read_config()?;
        let now = chrono::Utc::now().timestamp_millis();
        self.record_audit(AuditRecord {
            ts_ms: now,
            op: "current_account_token",
            rel_path: None,
            read_only_consent: None,
            allow_writes: None,
            for_deleting: None,
            account_id: cfg.account_id.as_deref(),
            outcome: if cfg.account_id.is_some() {
                "signed_in"
            } else {
                "signed_out"
            },
        });
        let Some(acct) = cfg.account_id else {
            return Ok(None);
        };
        let nonce = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.nonce = st.nonce.saturating_add(1);
            st.nonce
        };
        Ok(Some(Arc::new(SyntheticHarnessToken {
            account_id: acct,
            nonce,
        })))
    }

    fn unarchive_account_token(
        &self,
        archived_bytes: &[u8],
    ) -> Result<Arc<dyn OpaqueAccountToken>, IcloudError> {
        let s = std::str::from_utf8(archived_bytes).map_err(|_| IcloudError::TokenArchiveError {
            code: "invalid_utf8".to_string(),
        })?;
        let rest = s
            .strip_prefix("qa-synth-token:")
            .ok_or_else(|| IcloudError::TokenArchiveError {
                code: "invalid_prefix".to_string(),
            })?;
        let (acct, nonce_str) =
            rest.rsplit_once(':')
                .ok_or_else(|| IcloudError::TokenArchiveError {
                    code: "missing_nonce".to_string(),
                })?;
        let nonce: u64 = nonce_str.parse().map_err(|_| IcloudError::TokenArchiveError {
            code: "invalid_nonce".to_string(),
        })?;
        Ok(Arc::new(SyntheticHarnessToken {
            account_id: acct.to_string(),
            nonce,
        }))
    }

    fn item_state(&self, path: &Path) -> Result<UbiquitousItemState, IcloudError> {
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        let cfg = self.read_config()?;
        let rel = self.rel_from_container(path)?;

        let meta_res = fs::symlink_metadata(path);
        let placeholder_exists = icloud_placeholder_path(path).is_some_and(|p| p.exists());
        let (exists, is_regular_file, is_directory, is_symlink, file_size, file_identity) =
            match meta_res {
                Ok(meta) => {
                    let is_sym = meta.file_type().is_symlink();
                    let is_dir = !is_sym && meta.is_dir();
                    let is_file = !is_sym && meta.is_file();
                    (
                        true,
                        is_file,
                        is_dir,
                        is_sym,
                        is_file.then_some(meta.len()),
                        is_file.then(|| file_identity_from_metadata(&meta)),
                    )
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    (placeholder_exists, false, false, false, None, None)
                }
                Err(e) => return Err(sanitize_io_error(&e)),
            };

        if !exists {
            return Ok(UbiquitousItemState::missing());
        }

        let is_evicted = placeholder_exists || self.is_path_evicted(&cfg, &rel);
        let is_downloading = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .downloading_paths
            .contains(&rel);
        let download_status = if is_evicted {
            DownloadAvailability::NotDownloaded
        } else {
            DownloadAvailability::Current
        };

        let uploading_error = if let Some(raw) = cfg.uploading_error_paths.get(&rel) {
            Some(Self::parse_transfer_error(raw))
        } else if cfg.quota_exceeded && rel.starts_with("Documents/v2/libraries/") {
            Some((
                IcloudTransferErrorKind::QuotaExceeded,
                "quota_exceeded".to_string(),
            ))
        } else if cfg.offline && rel.starts_with("Documents/v2/libraries/") {
            Some((IcloudTransferErrorKind::Offline, "offline".to_string()))
        } else {
            None
        };

        let downloading_error = cfg
            .downloading_error_paths
            .get(&rel)
            .map(|raw| Self::parse_transfer_error(raw));

        let is_uploaded = is_regular_file && self.is_path_uploaded(&cfg, &rel);

        Ok(UbiquitousItemState {
            exists,
            is_regular_file,
            is_directory,
            is_symlink,
            is_uploaded,
            is_uploading: false,
            uploading_error,
            download_status,
            is_downloading,
            downloading_error,
            has_unresolved_conflicts: false,
            file_size,
            file_identity,
        })
    }

    fn start_downloading(&self, path: &Path) -> Result<(), IcloudError> {
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        let cfg = self.read_config()?;
        let rel = self.rel_from_container(path)?;
        let now = chrono::Utc::now().timestamp_millis();
        if cfg.offline {
            self.record_audit(AuditRecord {
                ts_ms: now,
                op: "start_downloading",
                rel_path: Some(&rel),
                read_only_consent: None,
                allow_writes: None,
                for_deleting: None,
                account_id: cfg.account_id.as_deref(),
                outcome: "offline",
            });
            return Err(IcloudError::Offline);
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if cfg.auto_materialize_on_download {
                st.downloading_paths.remove(&rel);
                st.materialized_paths.insert(rel.clone());
            } else {
                st.downloading_paths.insert(rel.clone());
            }
        }
        self.record_audit(AuditRecord {
            ts_ms: now,
            op: "start_downloading",
            rel_path: Some(&rel),
            read_only_consent: None,
            allow_writes: None,
            for_deleting: None,
            account_id: cfg.account_id.as_deref(),
            outcome: if cfg.auto_materialize_on_download {
                "materialized"
            } else {
                "requested"
            },
        });
        Ok(())
    }

    fn coordinate_read(
        &self,
        path: &Path,
        _without_changes: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        let cfg = self.read_config()?;
        let rel = self.rel_from_container(path)?;
        let res = accessor(path);
        self.record_audit(AuditRecord {
            ts_ms: chrono::Utc::now().timestamp_millis(),
            op: "coordinate_read",
            rel_path: Some(&rel),
            read_only_consent: None,
            allow_writes: None,
            for_deleting: None,
            account_id: cfg.account_id.as_deref(),
            outcome: if res.is_ok() { "ok" } else { "err" },
        });
        res
    }

    fn coordinate_write(
        &self,
        path: &Path,
        for_deleting: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        let cfg = self.read_config()?;
        let rel = self.rel_from_container(path)?;
        let allow_writes = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow_writes
            .unwrap_or(false);
        if !allow_writes {
            self.record_audit(AuditRecord {
                ts_ms: chrono::Utc::now().timestamp_millis(),
                op: "coordinate_write",
                rel_path: Some(&rel),
                read_only_consent: Some(true),
                allow_writes: Some(false),
                for_deleting: Some(for_deleting),
                account_id: cfg.account_id.as_deref(),
                outcome: "consent_required",
            });
            return Err(IcloudError::ConsentRequired);
        }
        if for_deleting {
            if let Some(raw_err) = cfg.delete_error_paths.get(&rel) {
                let (kind, detail) = Self::parse_transfer_error(raw_err);
                self.record_audit(AuditRecord {
                    ts_ms: chrono::Utc::now().timestamp_millis(),
                    op: "coordinate_write",
                    rel_path: Some(&rel),
                    read_only_consent: Some(false),
                    allow_writes: Some(true),
                    for_deleting: Some(true),
                    account_id: cfg.account_id.as_deref(),
                    outcome: &detail,
                });
                let err = match kind {
                    IcloudTransferErrorKind::Offline => IcloudError::Offline,
                    IcloudTransferErrorKind::QuotaExceeded => IcloudError::QuotaExceeded,
                    IcloudTransferErrorKind::LowDiskSpace => IcloudError::LowDiskSpace,
                    IcloudTransferErrorKind::PermissionDenied => IcloudError::PermissionDenied,
                    IcloudTransferErrorKind::Cancelled => IcloudError::Cancelled,
                    IcloudTransferErrorKind::CoordinatorFailed => {
                        IcloudError::CoordinatorFailed { code: detail }
                    }
                    IcloudTransferErrorKind::Transient => IcloudError::Io { code: detail },
                };
                return Err(err);
            }
        }
        let res = accessor(path);
        if res.is_ok() && !for_deleting && cfg.auto_confirm_uploads && !cfg.offline && !cfg.quota_exceeded {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .uploaded_paths
                .insert(rel.clone());
        }
        self.record_audit(AuditRecord {
            ts_ms: chrono::Utc::now().timestamp_millis(),
            op: "coordinate_write",
            rel_path: Some(&rel),
            read_only_consent: Some(false),
            allow_writes: Some(true),
            for_deleting: Some(for_deleting),
            account_id: cfg.account_id.as_deref(),
            outcome: if res.is_ok() { "ok" } else { "err" },
        });
        res
    }

    fn list_tree(
        &self,
        container_root: &Path,
        dir_path: &Path,
    ) -> Result<ListingResult, IcloudError> {
        if !is_off_main_thread() {
            return Err(IcloudError::MainThreadForbidden);
        }
        if container_root != self.container_root || !dir_path.starts_with(&self.container_root) {
            return Err(IcloudError::PathAliasingRejected);
        }
        let cfg = self.read_config()?;
        let rel = self.rel_from_container(dir_path).unwrap_or_default();
        if cfg.container_unavailable {
            self.record_audit(AuditRecord {
                ts_ms: chrono::Utc::now().timestamp_millis(),
                op: "list_tree",
                rel_path: Some(&rel),
                read_only_consent: None,
                allow_writes: None,
                for_deleting: None,
                account_id: cfg.account_id.as_deref(),
                outcome: "container_unavailable",
            });
            return Err(IcloudError::ContainerUnavailable);
        }
        let mut entries = Vec::new();
        let mut had_error = false;
        collect_synthetic_tree(
            &self.container_root,
            dir_path,
            &cfg,
            self,
            &mut entries,
            &mut had_error,
        );
        let listing_complete = cfg.listing_complete && !had_error;
        self.record_audit(AuditRecord {
            ts_ms: chrono::Utc::now().timestamp_millis(),
            op: "list_tree",
            rel_path: Some(&rel),
            read_only_consent: None,
            allow_writes: None,
            for_deleting: None,
            account_id: cfg.account_id.as_deref(),
            outcome: if listing_complete {
                "ok"
            } else {
                "incomplete"
            },
        });
        Ok(ListingResult {
            entries,
            listing_complete,
            authoritative_for_pruning: false,
        })
    }

    fn available_disk_bytes(&self, _path: &Path) -> Result<Option<u64>, IcloudError> {
        let cfg = self.read_config()?;
        Ok(Some(
            cfg.available_disk_bytes.unwrap_or(10 * 1024 * 1024 * 1024),
        ))
    }

    fn start_observers(
        &self,
        container_root: &Path,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
        if container_root != self.container_root {
            return Err(IcloudError::PathAliasingRejected);
        }
        let initial_cfg = self.read_config()?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop_flag);
        let config_path = self.config_path.clone();
        let docs_dir = self.container_root.join(ICLOUD_DOCUMENTS_SUBDIR);
        let initial_acct = initial_cfg.account_id.clone();

        let thread = std::thread::Builder::new()
            .name("quill-sync-qa-observer".into())
            .spawn(move || {
                let mut last_acct = initial_acct;
                let mut last_cfg_mtime = fs::metadata(&config_path).and_then(|m| m.modified()).ok();
                let mut last_docs_mtime = fs::metadata(&docs_dir).and_then(|m| m.modified()).ok();
                while !stop_for_thread.load(Ordering::Acquire) {
                    let sleep_until = Instant::now() + Duration::from_millis(250);
                    while Instant::now() < sleep_until && !stop_for_thread.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if stop_for_thread.load(Ordering::Acquire) {
                        break;
                    }
                    let cur_cfg_mtime = fs::metadata(&config_path).and_then(|m| m.modified()).ok();
                    if cur_cfg_mtime != last_cfg_mtime {
                        last_cfg_mtime = cur_cfg_mtime;
                        if let Ok(bytes) = fs::read(&config_path) {
                            if let Ok(cfg) = serde_json::from_slice::<SyntheticHarnessConfig>(&bytes)
                            {
                                if cfg.account_id != last_acct {
                                    last_acct = cfg.account_id;
                                    on_account_change();
                                } else {
                                    on_remote_change();
                                }
                            }
                        }
                    }
                    let cur_docs_mtime = fs::metadata(&docs_dir).and_then(|m| m.modified()).ok();
                    if cur_docs_mtime != last_docs_mtime {
                        last_docs_mtime = cur_docs_mtime;
                        on_remote_change();
                    }
                }
            })
            .map_err(|_| IcloudError::Io {
                code: "observer_thread_spawn_failed".to_string(),
            })?;

        self.record_audit(AuditRecord {
            ts_ms: chrono::Utc::now().timestamp_millis(),
            op: "start_observers",
            rel_path: None,
            read_only_consent: None,
            allow_writes: None,
            for_deleting: None,
            account_id: initial_cfg.account_id.as_deref(),
            outcome: "ok",
        });

        Ok(Box::new(SyntheticHarnessObserverHandle {
            stop_flag,
            thread: Mutex::new(Some(thread)),
        }))
    }
}

fn collect_synthetic_tree(
    container_root: &Path,
    dir_path: &Path,
    cfg: &SyntheticHarnessConfig,
    backend: &SyntheticQaIcloudBackend,
    out: &mut Vec<ListedContainerEntry>,
    had_error: &mut bool,
) {
    let rd = match fs::read_dir(dir_path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            *had_error = true;
            return;
        }
    };
    for entry_res in rd {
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
        let is_symlink = meta.file_type().is_symlink();
        let is_directory = !is_symlink && meta.is_dir();
        let name = entry.file_name().to_string_lossy().into_owned();
        let logical_rel = normalize_placeholder_relative_path(&rel_str);
        let is_placeholder = !is_directory
            && !is_symlink
            && (is_icloud_placeholder_name(&name) || backend.is_path_evicted(cfg, &logical_rel));
        out.push(ListedContainerEntry {
            relative_path: rel_str,
            is_directory,
            is_symlink,
            is_placeholder,
        });
        if is_directory {
            collect_synthetic_tree(container_root, &path, cfg, backend, out, had_error);
        }
    }
}
