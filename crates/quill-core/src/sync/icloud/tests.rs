//! Comprehensive local validation suite for the macOS iCloud adapter,
//! production `provider_managed` format path, single controlled sync worker,
//! and 359-book benchmark (#370 M4b).
//!
//! All tests run over disposable temporary directories, real temporary SQLite
//! libraries, real `Core::boot` instances, and `InjectedIcloudBackend` — zero
//! real Apple ubiquity APIs, live accounts, production paths, or installed
//! libraries are touched.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use rusqlite::params;
use tempfile::TempDir;

use crate::commands::{bookmarks, books};
use crate::db::Db;
use crate::error::AppResult;
use crate::host::{boot, BootConfig, Core, ShellHost};
use crate::secrets::Secrets;
use crate::sync::blob::{book_media_type, content_ref_from_bytes, cover_ref_from_bytes};
use crate::sync::capture::{capture_initial_library, with_synced_tx, BookCreateInput};
use crate::sync::format::{
    decode_manifest, encode_writer_generation_with_mode, LibraryId, ObjectKey, ProtectionMode,
    Sha256Digest, PROVIDER_MANAGED_DISCLOSURE_ID,
};
use crate::sync::merge::{BookFormat, ReadingPosition, ReadingStatus, Replica, ReplicaState, WriterId};
use crate::sync::publish::{
    load_destination, load_staged_generation_summary, BindingToken, ConfirmationStatus,
    DestinationStatus, ObjectMeta, ObjectSummary, ProviderError, ProviderResult,
    PublishCycleOutcome, PublicationRuntimeMode, PutOutcome, SyncObjectProvider,
};
use crate::sync::reconcile::{
    load_reconcile_state, prune_local_writer_history, reconcile, PruneOutcome, ReconcileOptions,
    ReconcileTrigger,
};
use crate::sync::worker::{
    validate_production_icloud_activation, FlushOutcome, ShutdownOutcome, SyncWorkerConfig,
    SyncWorkerProvider, WorkerState, SYNC_LIBRARY_UPDATED_EVENT, SYNC_STATUS_CHANGED_EVENT,
};

use super::simulated_backend::{
    InjectedIcloudBackend, SharedSimulatedIcloudContainer, SimulatedAccountToken,
};
use super::{
    bind_icloud_destination, confirm_icloud_account_switch, icloud_placeholder_path,
    resolve_icloud_container, resume_icloud_if_same_account, verify_or_pause_bound_account,
    AccountSwitchConfirmation, AccountVerification, DownloadScheduleDecision, IcloudConsent,
    IcloudError, IcloudObserverHandle, IcloudProvider, IcloudProviderConfig, IcloudSystemBackend,
    IcloudTransferErrorKind, OpaqueAccountToken, ResolvedIcloudContainer,
};

// -----------------------------------------------------------------------------
// Test Helpers
// -----------------------------------------------------------------------------

#[derive(Default)]
struct RecordingHost {
    events: Mutex<Vec<(String, serde_json::Value)>>,
}

impl RecordingHost {
    fn events(&self) -> Vec<(String, serde_json::Value)> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn clear(&self) {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn count_event(&self, name: &str) -> usize {
        self.events()
            .iter()
            .filter(|(ev, _)| ev == name)
            .count()
    }
}

impl ShellHost for RecordingHost {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((event.to_string(), payload));
    }

    fn emit_to(&self, _window: &str, event: &str, payload: serde_json::Value) {
        self.emit(event, payload);
    }

    fn open_url(&self, _url: &str) -> AppResult<()> {
        Ok(())
    }

    fn reveal_path(&self, _path: &Path) -> AppResult<()> {
        Ok(())
    }
}

fn consent_ok() -> IcloudConsent {
    IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap()
}

fn lib_id(raw: &str) -> LibraryId {
    LibraryId::parse(raw).unwrap()
}

fn make_png_cover(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    bytes.extend_from_slice(&[r, g, b, r ^ g, g ^ b, 0x01, 0x02, 0x03, 0x04, 0x05]);
    bytes
}

/// Boot a temporary `Core` strictly with `is_dev: true` so `host::boot`
/// never invokes `repair_legacy_mcp_configs` against a real `$HOME`
/// (`~/.claude.json` / `~/.codex/config.toml`). Production wire/format coverage
/// still exercises `PublicationRuntimeMode::Production` via the injected
/// backend.
fn boot_test_core(root: &Path) -> (Arc<Core>, Arc<RecordingHost>) {
    let host = Arc::new(RecordingHost::default());
    let config = BootConfig {
        app_data_base_dir: root.join("appdata"),
        log_dir: root.join("logs"),
        is_dev: true,
        mcp_binary_path: root.join("quill-mcp"),
        pdfium_path: None,
        dict_path: None,
        expected_identity: None,
    };
    let core = boot(config, host.clone()).unwrap();
    (core, host)
}

#[allow(clippy::too_many_arguments)]
fn seed_book_with_files(
    db: &Db,
    book_id: &str,
    format: BookFormat,
    title: &str,
    author: &str,
    body: &[u8],
    cover: Option<&[u8]>,
    progress: u8,
    locator: Option<&str>,
) -> (Sha256Digest, Option<Sha256Digest>) {
    let books_dir = db.data_dir.join("books");
    fs::create_dir_all(&books_dir).unwrap();
    let ext = match format {
        BookFormat::Epub => "epub",
        BookFormat::Pdf => "pdf",
    };
    let rel_path = format!("books/{book_id}.{ext}");
    fs::write(db.resolve_path(&rel_path), body).unwrap();
    let file_ref = content_ref_from_bytes(body, book_media_type(format)).unwrap();
    let file_digest = Sha256Digest::from_bytes(body);
    let cover_ref = cover_ref_from_bytes(cover).unwrap();
    let cover_digest = cover.map(Sha256Digest::from_bytes);
    let ts = 1_700_000_000_000i64;
    let status = if progress > 0 {
        ReadingStatus::Reading
    } else {
        ReadingStatus::Unread
    };
    let pos = ReadingPosition::new(status, progress, locator.map(str::to_string)).unwrap();

    with_synced_tx(db, |tx, ctx| {
        tx.execute(
            "INSERT INTO books
               (id, title, author, description, cover_path, file_path, format, genre,
                pages, status, progress, current_cfi, created_at, updated_at, cover_data)
             VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, 'fiction', NULL, ?6, ?7, ?8, ?9, ?9, ?10)",
            params![
                book_id,
                title,
                author,
                rel_path,
                format.as_str(),
                status.as_str(),
                progress as i64,
                locator,
                ts,
                cover,
            ],
        )?;
        ctx.record_book_created(
            tx,
            BookCreateInput {
                id: book_id,
                format,
                file_ref: file_ref.clone(),
                cover_ref: cover_ref.clone(),
                created_at: ts,
                title,
                author,
                description: None,
                genre: Some("fiction"),
                initial_position: pos.clone(),
            },
        )?;
        Ok(())
    })
    .unwrap();

    (file_digest, cover_digest)
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, predicate: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

fn assert_no_tmp_files_inside(dir: &Path) {
    fn walk(d: &Path) {
        let Ok(rd) = fs::read_dir(d) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.ends_with(".tmp") && !name.starts_with("stage-"),
                "temporary staging file must NEVER appear inside iCloud container: {}",
                p.display()
            );
            if p.is_dir() {
                walk(&p);
            }
        }
    }
    walk(dir);
}

fn assert_string_redacted(label: &str, text: &str, forbidden_needles: &[&str]) {
    for needle in forbidden_needles {
        assert!(
            !text.contains(needle),
            "privacy leak in {label}: found forbidden substring {needle:?} in {text:?}"
        );
    }
}

fn resolve_for_test(backend: &InjectedIcloudBackend) -> ResolvedIcloudContainer {
    resolve_icloud_container(backend, false, &consent_ok(), Duration::from_secs(1)).unwrap()
}

fn build_provider(
    backend: Arc<InjectedIcloudBackend>,
    resolved: ResolvedIcloudContainer,
    library_id: LibraryId,
    bound_token: Arc<dyn super::OpaqueAccountToken>,
    staging_dir: PathBuf,
) -> IcloudProvider<InjectedIcloudBackend> {
    IcloudProvider::new(
        backend,
        resolved,
        library_id,
        bound_token,
        staging_dir,
        IcloudProviderConfig::default(),
    )
    .unwrap()
}

fn capture_and_bind(
    db: &Db,
    secrets: &Secrets,
    backend: &InjectedIcloudBackend,
    lib: LibraryId,
) -> (
    BindingToken,
    Arc<dyn OpaqueAccountToken>,
    ResolvedIcloudContainer,
) {
    capture_initial_library(db).unwrap();
    bind_icloud_destination(db, secrets, backend, false, &consent_ok(), lib).unwrap()
}

fn default_fast_worker_config() -> SyncWorkerConfig {
    SyncWorkerConfig {
        local_edit_debounce: Duration::from_millis(60),
        local_edit_max_delay: Duration::from_millis(180),
        periodic_interval: Duration::from_secs(60),
        shutdown_timeout: Duration::from_secs(2),
        run_launch_pass: false,
    }
}

// =============================================================================
// 1. Activation Guards, Consent, Dev Refusal, Dormant Startup & Platform Guards
// =============================================================================

#[test]
fn activation_guards_consent_disclosure_dev_refusal_and_dormant_boot() {
    // Disclosure ID validation.
    assert_eq!(
        IcloudConsent::for_provider_managed_sync(""),
        Err(IcloudError::DisclosureNotAcknowledged)
    );
    assert_eq!(
        IcloudConsent::for_provider_managed_sync("wrong.disclosure.v0"),
        Err(IcloudError::DisclosureNotAcknowledged)
    );
    let ro = IcloudConsent::read_only_discovery();
    assert!(ro.is_read_only());
    assert!(!ro.has_provider_managed_disclosure());

    let ok = consent_ok();
    assert!(!ok.is_read_only());
    assert!(ok.has_provider_managed_disclosure());

    // Dev refusal always fires first.
    let lib = lib_id("lib-guard-01");
    assert_eq!(
        validate_production_icloud_activation(true, &ok, &lib),
        Err(IcloudError::RefusedInDev)
    );
    #[cfg(target_os = "macos")]
    {
        // Unbundled test binary cannot pass macOS production activation gate.
        assert_eq!(
            validate_production_icloud_activation(false, &ok, &lib),
            Err(IcloudError::RefusedUnbundled)
        );
        // Real MacOsIcloudBackend refuses dev AND unbundled hosts before
        // touching Apple ubiquity APIs or guessing HOME paths.
        let native = super::native_macos::MacOsIcloudBackend::new();
        assert_eq!(
            native.resolve_container_root(true, &ok, Duration::from_millis(50)),
            Err(IcloudError::RefusedInDev)
        );
        assert_eq!(
            native.resolve_container_root(false, &ok, Duration::from_millis(50)),
            Err(IcloudError::RefusedUnbundled)
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(
            validate_production_icloud_activation(false, &ok, &lib),
            Err(IcloudError::UnsupportedPlatform)
        );
    }

    // Injected backend also enforces dev refusal & disclosure requirement.
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-1", 1)));
    assert_eq!(
        backend.resolve_container_root(true, &ok, Duration::from_secs(1)),
        Err(IcloudError::RefusedInDev)
    );

    let (core, _host) = boot_test_core(dir.path());
    // Disabled by default at startup: zero worker threads, zero transfers.
    assert!(!core.sync_worker.is_active());
    assert_eq!(core.sync_worker.status().state, WorkerState::Disabled);
    assert_eq!(core.sync_worker.status().completed_passes, 0);
    core.notify_host_resume();
    assert_eq!(core.sync_worker.status().completed_passes, 0);
    assert_eq!(
        core.sync_worker.flush_now(Duration::from_millis(50), false),
        FlushOutcome::NotRunning
    );
    assert_eq!(
        core.sync_worker.shutdown(Duration::from_millis(50)),
        ShutdownOutcome::NotRunning
    );

    // Read-only consent cannot bind a destination for production sync.
    assert_eq!(
        bind_icloud_destination(
            &core.db,
            &core.secrets,
            backend.as_ref(),
            false,
            &ro,
            lib.clone()
        )
        .unwrap_err(),
        IcloudError::DisclosureNotAcknowledged
    );
    core.shutdown();
}

// =============================================================================
// 2. Namespace Isolation, Symlinks, Aliasing, Conflict Copies & Immutable Create
// =============================================================================

#[test]
fn namespace_isolation_symlinks_aliasing_conflict_copies_and_immutable_create() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let tok = SimulatedAccountToken::new("acct-ns", 1);
    let backend = shared.device_backend(Some(tok.clone()));
    let lib_a = lib_id("lib-ns-a");
    let lib_b = lib_id("lib-ns-b");
    let writer = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();

    // 0. Fresh container with initially missing `Documents/` directory:
    //    listing and sibling discovery return empty cleanly, and first write
    //    creates `Documents/v2/libraries/<id>/...` safely.
    {
        let fresh_shared =
            SharedSimulatedIcloudContainer::new(dir.path().join("fresh-no-docs")).unwrap();
        assert!(!fresh_shared.container_root().join("Documents").exists());
        let fresh_backend = fresh_shared.device_backend(Some(tok.clone()));
        let mut fresh_prov = build_provider(
            Arc::clone(&fresh_backend),
            resolve_for_test(fresh_backend.as_ref()),
            lib_a.clone(),
            Arc::new(tok.clone()),
            dir.path().join("fresh-staging"),
        );
        assert!(fresh_prov
            .list_prefix(&ObjectKey::library_prefix(&lib_a))
            .unwrap()
            .is_empty());
        assert!(fresh_prov.discover_sibling_libraries().unwrap().is_empty());
        let init_key = ObjectKey::manifest(lib_a.clone(), writer, 1).unwrap();
        assert!(matches!(
            fresh_prov.put_immutable(&init_key, br#"{"init":1}"#).unwrap(),
            PutOutcome::Staged { .. }
        ));
        assert!(fresh_shared
            .container_root()
            .join("Documents")
            .join(init_key.as_str())
            .exists());
    }

    // Place legacy iCloud Documents/ files outside Documents/v2/libraries/,
    // stray non-Documents v2/ data at container root, AND an M5a-style
    // `Documents/v2/libraries/<lib>/migrations/sha256-...json` baseline file;
    // legacy/stray files must be ignored and `migrations/` must stay distinct
    // from writer manifests, shared blobs, and sibling libraries.
    let docs_dir = shared.container_root().join("Documents");
    fs::create_dir_all(docs_dir.join("books")).unwrap();
    fs::write(docs_dir.join("legacy-library.db"), b"legacy-data").unwrap();
    fs::write(docs_dir.join("books").join("old-book.epub"), b"legacy-epub").unwrap();
    let stray_root_v2 = shared
        .container_root()
        .join("v2")
        .join("libraries")
        .join("lib-stray-outside-docs");
    fs::create_dir_all(&stray_root_v2).unwrap();
    fs::write(stray_root_v2.join("stray.json"), b"{}").unwrap();
    let migrations_dir = docs_dir
        .join("v2")
        .join("libraries")
        .join(lib_a.as_str())
        .join("migrations");
    fs::create_dir_all(&migrations_dir).unwrap();
    let migration_baseline_path = migrations_dir.join(
        "sha256-0000000000000000000000000000000000000000000000000000000000000000.json",
    );
    fs::write(
        &migration_baseline_path,
        br#"{"format_version":2,"protection_mode":"provider_managed"}"#,
    )
    .unwrap();

    let staging_dir = dir.path().join("local-staging");
    let mut prov = build_provider(
        Arc::clone(&backend),
        resolve_for_test(backend.as_ref()),
        lib_a.clone(),
        Arc::new(tok),
        staging_dir.clone(),
    );

    // 1. Cross-library keys and out-of-scope / traversal prefixes are rejected.
    let other_blob_key = ObjectKey::blob(lib_b.clone(), Sha256Digest::from_bytes(b"cross"));
    assert!(matches!(
        prov.put_immutable(&other_blob_key, b"cross"),
        Err(ProviderError::LocalSource { .. })
    ));
    assert!(matches!(
        prov.head(&other_blob_key),
        Err(ProviderError::LocalSource { .. })
    ));
    assert!(matches!(
        prov.get(&other_blob_key),
        Err(ProviderError::LocalSource { .. })
    ));
    for bad_prefix in [
        "Documents/",
        "v2/libraries/lib-ns-b/",
        "v2/libraries/lib-ns-a/../lib-ns-b/",
        "/etc/passwd",
        "",
    ] {
        assert!(
            matches!(prov.list_prefix(bad_prefix), Err(ProviderError::InvalidPrefix { .. })),
            "expected InvalidPrefix for {bad_prefix:?}"
        );
    }

    // Legacy Documents/ is never reported as a sibling library.
    assert!(prov.discover_sibling_libraries().unwrap().is_empty());

    // 2. Immutable create: stages locally, never creates `.tmp` inside container,
    //    never infers upload confirmation from local presence, never overwrites different bytes.
    let manifest_key = ObjectKey::manifest(lib_a.clone(), writer, 1).unwrap();
    let payload_v1 = br#"{"v":1}"#;
    let payload_v2 = br#"{"v":2}"#;

    let first = prov.put_immutable(&manifest_key, payload_v1).unwrap();
    assert!(matches!(first, PutOutcome::Staged { .. }));
    assert_no_tmp_files_inside(shared.container_root());

    // Staged but NOT uploaded -> hidden from head/get/list_prefix!
    assert_eq!(prov.head(&manifest_key).unwrap(), None);
    assert!(matches!(prov.get(&manifest_key), Err(ProviderError::NotFound { .. })));
    assert!(prov.list_prefix(&ObjectKey::library_prefix(&lib_a)).unwrap().is_empty());
    assert!(matches!(
        prov.confirmation_status(&manifest_key).unwrap(),
        ConfirmationStatus::Staged { .. }
    ));

    // Idempotent retry with IDENTICAL bytes while staged returns AlreadyStaged.
    assert!(matches!(
        prov.put_immutable(&manifest_key, payload_v1).unwrap(),
        PutOutcome::AlreadyStaged { .. }
    ));

    // Attempting to write DIFFERENT bytes to the same immutable key fails closed
    // with OccupiedKeyConflict and leaves original bytes untouched!
    assert!(matches!(
        prov.put_immutable(&manifest_key, payload_v2),
        Err(ProviderError::OccupiedKeyConflict { .. })
    ));
    assert_eq!(
        fs::read(
            shared
                .container_root()
                .join("Documents")
                .join(manifest_key.as_str())
        )
        .unwrap(),
        payload_v1
    );

    // After cloud upload confirmation, retry returns AlreadyConfirmed and head/get succeed.
    shared.confirm_upload(&manifest_key);
    assert!(matches!(
        prov.put_immutable(&manifest_key, payload_v1).unwrap(),
        PutOutcome::AlreadyConfirmed { .. }
    ));
    assert_eq!(prov.get(&manifest_key).unwrap(), payload_v1);

    // 3. Conflict copy filename (`...0001 2.json`) is ignored by list_prefix, and
    //    `has_unresolved_conflicts = true` fails head/get and ConfirmationStatus::Failed.
    let conflict_copy = shared
        .container_root()
        .join("Documents")
        .join(manifest_key.as_str().replace(".json", " 2.json"));
    fs::write(&conflict_copy, b"conflict-copy").unwrap();
    let listed = prov.list_prefix(&ObjectKey::library_prefix(&lib_a)).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, manifest_key);
    let _ = fs::remove_file(&conflict_copy);

    shared.set_unresolved_conflict(&manifest_key, true);
    assert!(matches!(
        prov.confirmation_status(&manifest_key).unwrap(),
        ConfirmationStatus::Failed { ref reason, .. } if reason.contains("unresolved_conflict")
    ));
    assert!(prov.head(&manifest_key).is_err());
    assert!(prov.get(&manifest_key).is_err());
    shared.set_unresolved_conflict(&manifest_key, false);

    // 4. Streamed multi-chunk (>256 KiB) file put + shared blob delete refusal + SQLite rejection.
    let large_payload = vec![0x42u8; 300 * 1024];
    let large_meta = ObjectMeta::from_bytes(&large_payload);
    let large_blob_key = ObjectKey::blob(lib_a.clone(), large_meta.digest.clone());
    let large_src = dir.path().join("large-book.epub");
    fs::write(&large_src, &large_payload).unwrap();
    let put_large = prov
        .put_immutable_file(&large_blob_key, &large_src, &large_meta)
        .unwrap();
    assert!(matches!(put_large, PutOutcome::Staged { .. }));
    assert_no_tmp_files_inside(shared.container_root());
    // Shared blobs cannot be deleted via pruning.
    assert!(matches!(
        prov.delete(&large_blob_key),
        Err(ProviderError::LocalSource { .. })
    ));

    // SQLite header blob rejected before staging.
    let sqlite_bytes = b"SQLite format 3\0not-allowed-in-icloud";
    let sqlite_key = ObjectKey::blob(lib_a.clone(), Sha256Digest::from_bytes(sqlite_bytes));
    assert!(matches!(
        prov.put_immutable(&sqlite_key, sqlite_bytes),
        Err(ProviderError::LocalSource { .. })
    ));

    // 5. Symlink rejection (container root, intermediate dir, leaf file, and local source file).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link_root = dir.path().join("symlink-container");
        symlink(shared.container_root(), &link_root).unwrap();
        let link_shared = SharedSimulatedIcloudContainer::new(link_root.clone()).unwrap();
        let link_backend =
            link_shared.device_backend(Some(SimulatedAccountToken::new("acct-ns", 1)));
        let link_resolved = resolve_icloud_container(
            link_backend.as_ref(),
            false,
            &consent_ok(),
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(
            IcloudProvider::new(
                Arc::clone(&link_backend),
                link_resolved,
                lib_a.clone(),
                Arc::new(SimulatedAccountToken::new("acct-ns", 1)),
                staging_dir.clone(),
                IcloudProviderConfig::default(),
            )
            .err(),
            Some(IcloudError::SymlinkRejected)
        );

        let sym_blob_key = ObjectKey::blob(lib_a.clone(), Sha256Digest::from_bytes(b"sym-target"));
        let sym_path = shared
            .container_root()
            .join("Documents")
            .join(sym_blob_key.as_str());
        fs::create_dir_all(sym_path.parent().unwrap()).unwrap();
        let outside = dir.path().join("outside-secret.txt");
        fs::write(&outside, b"outside").unwrap();
        symlink(&outside, &sym_path).unwrap();
        assert!(matches!(
            prov.head(&sym_blob_key),
            Err(ProviderError::LocalSource { ref detail, .. }) if detail == "symlink_rejected"
        ));
        assert!(matches!(
            prov.get(&sym_blob_key),
            Err(ProviderError::LocalSource { ref detail, .. }) if detail == "symlink_rejected"
        ));
        let _ = fs::remove_file(&sym_path);

        let src_link = dir.path().join("src-link.epub");
        symlink(&large_src, &src_link).unwrap();
        assert!(matches!(
            prov.put_immutable_file(&sym_blob_key, &src_link, &large_meta),
            Err(ProviderError::LocalSource { ref detail, .. }) if detail == "symlink_rejected"
        ));

        // Symlinked `Documents` directory inside container must also be rejected!
        let sym_docs_container = dir.path().join("sym-docs-container");
        fs::create_dir_all(&sym_docs_container).unwrap();
        symlink(&docs_dir, sym_docs_container.join("Documents")).unwrap();
        let sym_docs_shared = SharedSimulatedIcloudContainer::new(sym_docs_container).unwrap();
        let sym_docs_backend =
            sym_docs_shared.device_backend(Some(SimulatedAccountToken::new("acct-ns", 1)));
        let sym_docs_prov = build_provider(
            Arc::clone(&sym_docs_backend),
            resolve_for_test(sym_docs_backend.as_ref()),
            lib_a.clone(),
            Arc::new(SimulatedAccountToken::new("acct-ns", 1)),
            staging_dir.clone(),
        );
        assert!(matches!(
            sym_docs_prov.head(&manifest_key),
            Err(ProviderError::LocalSource { ref detail, .. }) if detail == "symlink_rejected"
        ));
    }

    // Legacy Documents/ files and M5a migrations/ file remain completely untouched.
    assert!(docs_dir.join("legacy-library.db").exists());
    assert!(migration_baseline_path.exists());
}

// =============================================================================
// 3. Staging vs Upload Confirmation, Quota, Offline, Low Space & Restart Recovery
// =============================================================================

#[test]
fn staging_vs_upload_confirmation_quota_offline_low_space_and_restart_recovery() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let tok = SimulatedAccountToken::new("acct-stage", 10);
    let backend_a = shared.device_backend(Some(tok.clone()));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-stage", 20)));
    let lib = lib_id("lib-stage-01");

    let db_a_dir = dir.path().join("dev-a");
    let db_a = Db::init(&db_a_dir).unwrap();
    let secrets_a = Secrets::init(&db_a_dir).unwrap();
    let (token_a, bound_tok_a, root_a) = capture_and_bind(&db_a, &secrets_a, backend_a.as_ref(), lib.clone());

    seed_book_with_files(
        &db_a,
        "book-stage-1",
        BookFormat::Epub,
        "Staged Book",
        "Author S",
        b"PK\x03\x04staged-book-bytes",
        None,
        33,
        Some("epubcfi(/6/4!/4/2)"),
    );

    let mut prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a.clone(),
        lib.clone(),
        bound_tok_a,
        dir.path().join("staging-a"),
    );
    let prov_b = build_provider(
        Arc::clone(&backend_b),
        resolve_for_test(backend_b.as_ref()),
        lib.clone(),
        Arc::new(SimulatedAccountToken::new("acct-stage", 20)),
        dir.path().join("staging-b"),
    );

    // Pass 1: stages locally inside container, NOT yet confirmed uploaded.
    let rep1 = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(matches!(
        rep1.publish,
        PublishCycleOutcome::StagedPendingConfirmation { .. }
    ));
    assert!(!rep1.verified_complete);
    assert!(rep1.last_verified_sync_at.is_none());
    // Peer B sees ZERO uploaded objects while A is only locally staged!
    assert!(prov_b.list_prefix(&ObjectKey::library_prefix(&lib)).unwrap().is_empty());

    // Inject quota exceeded on staged manifest key -> preserved in SQLite as failed stage.
    let staged = load_staged_generation_summary(&db_a, &token_a.destination)
        .unwrap()
        .expect("staged generation must exist");
    shared.set_upload_error(
        &staged.manifest_key,
        IcloudTransferErrorKind::QuotaExceeded,
        "icloud storage full",
    );
    let rep_quota = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(!rep_quota.verified_complete);
    assert!(
        load_staged_generation_summary(&db_a, &token_a.destination)
            .unwrap()
            .is_some(),
        "staged work must survive quota exceeded"
    );

    // Simulate app restart (fresh Db, Secrets, and IcloudProvider) while offline & low disk space.
    drop(prov_a);
    drop(db_a);
    drop(secrets_a);

    let db_a_reopened = Db::init(&db_a_dir).unwrap();
    let secrets_a_reopened = Secrets::init(&db_a_dir).unwrap();
    assert_eq!(
        verify_or_pause_bound_account(
            &db_a_reopened,
            &secrets_a_reopened,
            backend_a.as_ref(),
            &token_a.destination,
        )
        .unwrap(),
        AccountVerification::Matched
    );
    let mut prov_a2 = build_provider(
        Arc::clone(&backend_a),
        root_a,
        lib.clone(),
        Arc::new(SimulatedAccountToken::new("acct-stage", 99)),
        dir.path().join("staging-a2"),
    );

    // Offline + low disk space still preserve staged work without corruption.
    shared.set_upload_error(
        &staged.manifest_key,
        IcloudTransferErrorKind::Offline,
        "network unreachable",
    );
    backend_a.set_available_disk_bytes(Some(1024));
    let _ = reconcile(
        &db_a_reopened,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a2,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            force_retry_failed: true,
            ..Default::default()
        },
    );
    assert!(
        load_staged_generation_summary(&db_a_reopened, &token_a.destination)
            .unwrap()
            .is_some(),
        "staged work must survive restart + offline + low disk space"
    );

    // Clear conditions, confirm uploads in simulated cloud, and retry -> Confirmed!
    backend_a.set_available_disk_bytes(Some(10 * 1024 * 1024 * 1024));
    shared.clear_upload_error(&staged.manifest_key);
    shared.confirm_all_staged_uploads();

    let rep_recovered = reconcile(
        &db_a_reopened,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a2,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        matches!(
            rep_recovered.publish,
            PublishCycleOutcome::Confirmed { generation: 1, .. }
                | PublishCycleOutcome::UpToDate { .. }
        ),
        "expected Confirmed generation 1 or UpToDate (credited in remote check), got {:?}",
        rep_recovered.publish
    );
    assert!(
        load_staged_generation_summary(&db_a_reopened, &token_a.destination)
            .unwrap()
            .is_none(),
        "staged generation must be cleared once confirmed"
    );
    let confirmed_gen: i64 = db_a_reopened
        .reader()
        .query_row(
            "SELECT MAX(last_confirmed_generation) FROM sync_destination_writers
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token_a.destination.provider,
                token_a.destination.account_id,
                token_a.destination.library_id.as_str(),
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(confirmed_gen, 1);
    assert!(rep_recovered.verified_complete);
    assert!(rep_recovered.last_verified_sync_at.is_some());
    assert!(
        !prov_b.list_prefix(&ObjectKey::library_prefix(&lib)).unwrap().is_empty(),
        "peer must now observe confirmed objects"
    );
}

// =============================================================================
// 4. Placeholders, Bounded Download Concurrency, Backoff, Cancellation &
//    Delayed Cover Never Blocking Reading
// =============================================================================

#[test]
fn placeholders_bounded_concurrency_backoff_cancellation_and_delayed_cover() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-dl-01");
    let tok_a = SimulatedAccountToken::new("acct-dl", 1);
    let tok_b = SimulatedAccountToken::new("acct-dl", 2);
    let backend_b = shared.device_backend(Some(tok_b.clone()));

    // Part A: Bounded download scheduler (max_concurrent = 2), exponential backoff, low space, cancellation.
    let clock = Arc::new(AtomicI64::new(10_000));
    let clock_clone = Arc::clone(&clock);
    let resolved_sched = resolve_icloud_container(
        backend_b.as_ref(),
        false,
        &consent_ok(),
        Duration::from_secs(1),
    )
    .unwrap();
    let prov_sched = IcloudProvider::new(
        Arc::clone(&backend_b),
        resolved_sched,
        lib.clone(),
        Arc::new(tok_b.clone()),
        dir.path().join("staging-sched"),
        IcloudProviderConfig {
            max_concurrent_downloads: 2,
            min_free_space_bytes: 1_000_000,
            download_initial_backoff_ms: 2_000,
            download_max_backoff_ms: 16_000,
            clock_ms: Arc::new(move || clock_clone.load(Ordering::Acquire)),
        },
    )
    .unwrap();

    let keys: Vec<ObjectKey> = (0..5u8)
        .map(|i| ObjectKey::blob(lib.clone(), Sha256Digest::from_bytes(&[i; 16])))
        .collect();
    for k in &keys {
        let p = shared
            .container_root()
            .join("Documents")
            .join(k.as_str());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"placeholder-content").unwrap();
        shared.confirm_upload(k);
        backend_b.mark_evicted(k);
    }

    assert_eq!(
        prov_sched.request_placeholder_download(&keys[0], false).unwrap(),
        DownloadScheduleDecision::Requested
    );
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[0], false).unwrap(),
        DownloadScheduleDecision::AlreadyInFlight
    );
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[1], false).unwrap(),
        DownloadScheduleDecision::Requested
    );
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[2], false).unwrap(),
        DownloadScheduleDecision::DeferredConcurrencyLimit
    );
    let snap = prov_sched.download_scheduler_snapshot();
    assert_eq!(snap.peak_concurrent, 2);
    assert_eq!(snap.in_flight_count, 2);

    // Materialize keys[0] -> frees a slot!
    backend_b.materialize_download(&keys[0]);
    // Inject offline error on keys[2] -> triggers backoff!
    backend_b.set_download_error(&keys[2], IcloudTransferErrorKind::Offline, "offline");
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[2], false).unwrap(),
        DownloadScheduleDecision::Failed(IcloudTransferErrorKind::Offline)
    );
    // Immediate retry is deferred by backoff until clock advances by 2000ms.
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[2], false).unwrap(),
        DownloadScheduleDecision::DeferredBackoff
    );
    clock.fetch_add(2_500, Ordering::AcqRel);
    backend_b.clear_download_error(&keys[2]);
    // Low disk space defers download safely.
    backend_b.set_available_disk_bytes(Some(100));
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[2], false).unwrap(),
        DownloadScheduleDecision::DeferredLowDiskSpace
    );
    backend_b.set_available_disk_bytes(Some(10 * 1024 * 1024));
    // Force retry bypasses backoff!
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[2], true).unwrap(),
        DownloadScheduleDecision::Requested
    );
    // Cancel cancels all transfers immediately!
    prov_sched.cancel();
    assert!(prov_sched.is_cancelled());
    assert_eq!(
        prov_sched.request_placeholder_download(&keys[3], false),
        Err(IcloudError::Cancelled)
    );
    prov_sched.reset_cancellation();

    // Part B: Two SQLite libraries in a clean isolated container — delayed cover
    // MUST NOT block reading EPUB or PDF!
    let shared_b = SharedSimulatedIcloudContainer::new(dir.path().join("icloud-part-b")).unwrap();
    let backend_a = shared_b.device_backend(Some(tok_a));
    let backend_b = shared_b.device_backend(Some(tok_b));
    let lib = lib_id("lib-dl-02");
    let db_a = Db::init(&dir.path().join("lib-a")).unwrap();
    let sec_a = Secrets::init(&dir.path().join("lib-a")).unwrap();
    let db_b = Db::init(&dir.path().join("lib-b")).unwrap();
    let sec_b = Secrets::init(&dir.path().join("lib-b")).unwrap();

    let (token_a, bound_a, root_a) = capture_and_bind(&db_a, &sec_a, backend_a.as_ref(), lib.clone());
    let (token_b, bound_b, root_b) = capture_and_bind(&db_b, &sec_b, backend_b.as_ref(), lib.clone());

    let epub_bytes = b"PK\x03\x04readable-epub-despite-delayed-cover";
    let cover_bytes = make_png_cover(10, 200, 150);
    let pdf_bytes = b"%PDF-1.7\n%readable-pdf-despite-delayed-cover";
    let (epub_digest, cover_digest_opt) = seed_book_with_files(
        &db_a,
        "book-epub-cov",
        BookFormat::Epub,
        "Delayed Cover Book",
        "Author C",
        epub_bytes,
        Some(&cover_bytes),
        20,
        Some("epubcfi(/6/4!/4/2)"),
    );
    let (pdf_digest, _) = seed_book_with_files(
        &db_a,
        "book-pdf-ok",
        BookFormat::Pdf,
        "Immediate PDF",
        "Author P",
        pdf_bytes,
        None,
        5,
        Some("pdf:v1:p1:0,0,100,100"),
    );

    let mut prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a,
        lib.clone(),
        bound_a,
        dir.path().join("stage-a"),
    );
    let mut prov_b = build_provider(
        Arc::clone(&backend_b),
        root_b,
        lib.clone(),
        bound_b,
        dir.path().join("stage-b"),
    );

    // Mac A publishes and uploads everything.
    let _ = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared_b.confirm_all_staged_uploads();
    let rep_a_done = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_a_done.verified_complete);

    // Evict ONLY the cover blob on Mac B (simulating a delayed cover placeholder!).
    let cover_key = ObjectKey::blob(lib.clone(), cover_digest_opt.unwrap());
    backend_b.mark_evicted(&cover_key);
    backend_b.clear_download_requests();

    // Mac B reconciles: BOTH books MUST download & be readable immediately even
    // though the cover is still an unresolved placeholder!
    let rep_b_partial = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert_eq!(rep_b_partial.downloads.installed_books, 2);
    assert_eq!(rep_b_partial.downloads.installed_covers, 0);
    assert!(rep_b_partial.has_unresolved_placeholders);
    assert!(!rep_b_partial.verified_complete);
    assert!(rep_b_partial.last_verified_sync_at.is_none());
    assert!(
        backend_b
            .download_requests()
            .contains(&format!("Documents/{}", cover_key.as_str())),
        "adapter must request download of evicted cover"
    );

    // Verify both EPUB and PDF files exist on Mac B with exact SHA-256 digests.
    let b_epub_bytes = fs::read(db_b.resolve_path("books/book-epub-cov.epub")).unwrap();
    let b_pdf_bytes = fs::read(db_b.resolve_path("books/book-pdf-ok.pdf")).unwrap();
    assert_eq!(Sha256Digest::from_bytes(&b_epub_bytes), epub_digest);
    assert_eq!(Sha256Digest::from_bytes(&b_pdf_bytes), pdf_digest);

    // Now materialize the cover placeholder on Mac B -> next pass completes cleanly!
    backend_b.materialize_download(&cover_key);
    let rep_b_full = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_b_full.downloads.installed_covers, 1);
    assert!(!rep_b_full.has_unresolved_placeholders);
    assert!(rep_b_full.verified_complete);
    assert!(rep_b_full.last_verified_sync_at.is_some());
    let stored_cover: Option<Vec<u8>> = db_b
        .reader()
        .query_row(
            "SELECT cover_data FROM books WHERE id = 'book-epub-cov'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_cover.as_deref(), Some(cover_bytes.as_slice()));
}

// =============================================================================
// 5. Coordinator Failures, Corrupt Bytes & Incomplete-Listing Pruning Safety
// =============================================================================

#[test]
fn coordinator_failures_corrupt_bytes_and_incomplete_listing_pruning_safety() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-prune-01");
    let tok_a = SimulatedAccountToken::new("acct-prune", 1);
    let tok_b = SimulatedAccountToken::new("acct-prune", 2);
    let backend_a = shared.device_backend(Some(tok_a.clone()));
    let backend_b = shared.device_backend(Some(tok_b.clone()));

    let db_a = Db::init(&dir.path().join("a")).unwrap();
    let sec_a = Secrets::init(&dir.path().join("a")).unwrap();
    let db_b = Db::init(&dir.path().join("b")).unwrap();
    let sec_b = Secrets::init(&dir.path().join("b")).unwrap();
    let (token_a, bound_a, root_a) = capture_and_bind(&db_a, &sec_a, backend_a.as_ref(), lib.clone());
    let (token_b, bound_b, root_b) = capture_and_bind(&db_b, &sec_b, backend_b.as_ref(), lib.clone());

    let original_epub = b"PK\x03\x04intact-local-epub-bytes";
    let (epub_digest, _) = seed_book_with_files(
        &db_a,
        "book-p1",
        BookFormat::Epub,
        "Prune Safety Book",
        "Author Q",
        original_epub,
        None,
        10,
        Some("epubcfi(/6/2!/4/2)"),
    );

    let mut prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a,
        lib.clone(),
        bound_a,
        dir.path().join("stage-a"),
    );
    let mut prov_b = build_provider(
        Arc::clone(&backend_b),
        root_b,
        lib.clone(),
        bound_b,
        dir.path().join("stage-b"),
    );

    // 1. Coordinator write failure surfaces transiently (NeedsRetry) without crashing
    //    or corrupting staged work, and recovers on retry!
    backend_a.fail_next_coordinator_write(IcloudError::CoordinatorFailed {
        code: "busy_timeout".to_string(),
    });
    let rep_coord_fail = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(
        matches!(
            rep_coord_fail.publish,
            PublishCycleOutcome::NeedsRetry { failed_objects, .. } if failed_objects >= 1
        ),
        "coordinator write failure should record NeedsRetry, got {:?}",
        rep_coord_fail.publish
    );
    assert!(!rep_coord_fail.verified_complete);

    // Keep `authoritative_for_pruning = false` (matching real macOS iCloud
    // Drive) while publishing 5 generations: publication succeeds on a locally
    // complete listing, while pruning MUST be `SkippedUnsafe` because native
    // directory enumeration cannot prove remote completeness!
    backend_a.set_authoritative_for_pruning(false);
    let mut manifest_keys = Vec::new();
    for gen_idx in 1..=5i32 {
        if gen_idx > 1 {
            books::do_update_reading_progress(
                "book-p1",
                10 + gen_idx * 10,
                Some(&format!("epubcfi(/6/2!/4/{gen_idx})")),
                &db_a,
            )
            .unwrap();
        }
        let r1 = reconcile(
            &db_a,
            &token_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Manual,
            &ReconcileOptions::default(),
        )
        .unwrap();
        if let PublishCycleOutcome::StagedPendingConfirmation { manifest_key, .. } = r1.publish {
            manifest_keys.push(manifest_key);
        }
        shared.confirm_all_staged_uploads();
        let r2 = reconcile(
            &db_a,
            &token_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Manual,
            &ReconcileOptions::default(),
        )
        .unwrap();
        if gen_idx <= 3 {
            assert_eq!(
                r2.prune,
                PruneOutcome::NotNeeded,
                "gen {gen_idx} is within 3-generation retention window"
            );
        } else {
            assert!(
                matches!(r2.prune, PruneOutcome::SkippedUnsafe { .. }),
                "MUST NEVER prune while authoritative_for_pruning is false (gen {gen_idx}), got {:?}",
                r2.prune
            );
        }
    }
    assert_eq!(manifest_keys.len(), 5);
    let docs_root = shared.container_root().join("Documents");
    assert!(docs_root.join(manifest_keys[0].as_str()).exists());
    assert!(docs_root.join(manifest_keys[1].as_str()).exists());

    // Incomplete listing (`listing_complete == false`) MUST block unsafe
    // publication, block pruning, AND refuse `verified_complete = true`!
    backend_a.set_authoritative_for_pruning(true);
    backend_a.set_listing_complete(false);
    let r_incomplete_idle = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(!r_incomplete_idle.verified_complete);
    assert!(r_incomplete_idle.unresolved_discovery_reason.is_some());
    assert!(matches!(
        r_incomplete_idle.prune,
        PruneOutcome::SkippedUnsafe { .. }
    ));

    // A local edit made while listing is incomplete MUST refuse publication
    // rather than publishing on an incomplete remote view!
    books::do_update_reading_progress(
        "book-p1",
        75,
        Some("epubcfi(/6/2!/4/incomplete-blocked)"),
        &db_a,
    )
    .unwrap();
    let err_incomplete_pub = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(
        err_incomplete_pub
            .to_string()
            .contains("incomplete_discovery"),
        "incomplete listing must refuse unsafe publication, got {err_incomplete_pub:?}"
    );

    // Place an M5a migration baseline under `Documents/v2/libraries/<lib>/migrations/`
    // to prove it stays completely separate from writer manifests and safe writer pruning!
    let mig_baseline = docs_root
        .join("v2")
        .join("libraries")
        .join(lib.as_str())
        .join("migrations")
        .join("sha256-1111111111111111111111111111111111111111111111111111111111111111.json");
    fs::create_dir_all(mig_baseline.parent().unwrap()).unwrap();
    fs::write(&mig_baseline, br#"{"format_version":2,"protection_mode":"provider_managed"}"#)
        .unwrap();

    // 2. Omitted manifest also blocks publication, pruning, and `verified_complete`.
    backend_a.set_listing_complete(true);
    backend_a.omit_from_listing(&manifest_keys[0]);
    let err_omit_pub = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(err_omit_pub.to_string().contains("incomplete_discovery"));
    backend_a.restore_to_listing(&manifest_keys[0]);

    // 2b. Canonical `item_state` error on a manifest blocks publication and
    //     `verified_complete` without crashing healthy discovery.
    backend_a.set_item_state_error(
        &manifest_keys[0],
        IcloudError::Io {
            code: "transient_stat_err".to_string(),
        },
    );
    let err_item_state = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(err_item_state.to_string().contains("incomplete_discovery"));
    backend_a.clear_item_state_error(&manifest_keys[0]);

    // Publish and confirm the pending local edit while `authoritative_for_pruning`
    // is false so all 6 generations stay on disk for the eviction/stray/prune checks.
    backend_a.set_authoritative_for_pruning(false);
    let r_pub_ok = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    if let PublishCycleOutcome::StagedPendingConfirmation { manifest_key, .. } = r_pub_ok.publish {
        manifest_keys.push(manifest_key);
    }
    shared.confirm_all_staged_uploads();
    let r_pub_confirm = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(r_pub_confirm.verified_complete);
    assert_eq!(manifest_keys.len(), 6);
    backend_a.set_authoritative_for_pruning(true);

    // 3. Evicted placeholder manifest also blocks pruning.
    backend_a.mark_evicted(&manifest_keys[0]);
    let r_evict = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(matches!(r_evict.prune, PruneOutcome::SkippedUnsafe { .. }));
    backend_a.materialize_download(&manifest_keys[0]);

    // 4. Stray conflict copy inside writer dir also blocks pruning.
    let stray = docs_root.join(manifest_keys[0].as_str().replace(".json", " 2.json"));
    fs::write(&stray, b"conflict").unwrap();
    let r_stray = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(matches!(r_stray.prune, PruneOutcome::SkippedUnsafe { .. }));
    fs::remove_file(&stray).unwrap();

    // 5. Provable complete listing safely prunes Gen 1..3 while preserving Gen 4..6 and shared blob!
    let r_pruned = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(
        matches!(r_pruned.prune, PruneOutcome::Pruned { ref deleted_manifests, .. } if deleted_manifests.len() == 3),
        "expected safe prune of 3 old manifests, got {:?}",
        r_pruned.prune
    );
    assert!(!docs_root.join(manifest_keys[0].as_str()).exists());
    assert!(!docs_root.join(manifest_keys[1].as_str()).exists());
    assert!(!docs_root.join(manifest_keys[2].as_str()).exists());
    assert!(docs_root.join(manifest_keys[3].as_str()).exists());
    assert!(docs_root.join(manifest_keys[4].as_str()).exists());
    assert!(docs_root.join(manifest_keys[5].as_str()).exists());
    let epub_blob_key = ObjectKey::blob(lib.clone(), epub_digest.clone());
    assert!(docs_root.join(epub_blob_key.as_str()).exists());
    assert!(
        mig_baseline.exists(),
        "writer pruning must NEVER remove M5a migrations/ objects"
    );

    // 6. Mac B syncs cleanly, then coordinator read failure & corrupt remote blob never damage Mac B's readable copy!
    let rep_b_ok = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_ok.verified_complete);
    assert_eq!(
        fs::read(db_b.resolve_path("books/book-p1.epub")).unwrap(),
        original_epub
    );

    // Coordinator read failure on Mac B fails transiently without damaging local DB or file.
    backend_b.fail_next_coordinator_read(IcloudError::CoordinatorFailed {
        code: "read_cancelled".to_string(),
    });
    let _ = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Periodic,
        &ReconcileOptions::default(),
    );
    assert_eq!(
        fs::read(db_b.resolve_path("books/book-p1.epub")).unwrap(),
        original_epub
    );

    // Tamper remote blob bytes on disk -> a fresh device C MUST reject the corrupt blob (never install corrupt bytes!).
    let blob_path = docs_root.join(epub_blob_key.as_str());
    fs::write(&blob_path, b"CORRUPT-BYTES-REPLACING-EPUB").unwrap();
    let db_c = Db::init(&dir.path().join("c")).unwrap();
    let sec_c = Secrets::init(&dir.path().join("c")).unwrap();
    let backend_c = shared.device_backend(Some(SimulatedAccountToken::new("acct-prune", 3)));
    let (token_c, bound_c, root_c) = capture_and_bind(&db_c, &sec_c, backend_c.as_ref(), lib.clone());
    let mut prov_c = build_provider(
        Arc::clone(&backend_c),
        root_c,
        lib.clone(),
        bound_c,
        dir.path().join("stage-c"),
    );
    let rep_c = reconcile(
        &db_c,
        &token_c,
        PublicationRuntimeMode::Production,
        &mut prov_c,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert_eq!(rep_c.downloads.installed_books, 0);
    assert!(!rep_c.verified_complete);
    assert!(
        !db_c.resolve_path("books/book-p1.epub").exists(),
        "corrupt blob must NEVER be installed as readable book"
    );
    // Mac B's already-installed readable book remains completely intact!
    assert_eq!(
        fs::read(db_b.resolve_path("books/book-p1.epub")).unwrap(),
        original_epub
    );
}

// =============================================================================
// 6. Opaque Account Binding, Native Equality, Mid-Flight Switch, Stale Callbacks
//    & Privacy/Redaction Audit
// =============================================================================

#[test]
fn account_binding_native_equality_mid_flight_change_stale_callbacks_and_redaction() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-acct-01");
    let tok_alpha_launch1 = SimulatedAccountToken::new("apple-acct-alpha-secret", 111);
    let tok_alpha_launch2 = SimulatedAccountToken::new("apple-acct-alpha-secret", 999);
    let tok_beta = SimulatedAccountToken::new("apple-acct-beta-secret", 222);

    // Prove serialized archive bytes differ across launches while native equality matches!
    assert_ne!(
        tok_alpha_launch1.archive_bytes().unwrap(),
        tok_alpha_launch2.archive_bytes().unwrap()
    );
    assert!(tok_alpha_launch1.token_equals(&tok_alpha_launch2));
    assert!(!tok_alpha_launch1.token_equals(&tok_beta));
    assert_eq!(
        format!("{tok_alpha_launch1:?}"),
        "SimulatedAccountToken(<redacted>)"
    );

    let backend = shared.device_backend(Some(tok_alpha_launch1.clone()));
    let (core, host) = boot_test_core(dir.path());

    let (token, bound_tok, root) = capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());

    // Opaque ID in SQLite must NEVER contain raw token or Apple account identifier.
    assert!(token.destination.account_id.starts_with("icloud-acct-"));
    assert!(!token.destination.account_id.contains("apple-acct-alpha"));
    assert!(!token.destination.account_id.contains("sim-token"));

    // Relaunch with DIFFERENT archived bytes for the SAME logical account -> native equality matches!
    backend.set_account(Some(tok_alpha_launch2.clone()));
    assert_eq!(
        verify_or_pause_bound_account(
            &core.db,
            &core.secrets,
            backend.as_ref(),
            &token.destination,
        )
        .unwrap(),
        AccountVerification::Matched
    );

    // Attach SyncWorker on Core and verify active observer registration.
    let prov = build_provider(
        Arc::clone(&backend),
        root,
        lib.clone(),
        bound_tok,
        dir.path().join("staging"),
    );
    let session_gen = core
        .sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov,
            default_fast_worker_config(),
        )
        .unwrap();
    assert_eq!(backend.active_observer_count(), 1);

    // Mid-flight account sign-out via active observer notification!
    backend.set_account(None);
    backend.fire_account_change();
    assert!(
        wait_until(Duration::from_secs(2), || {
            core.sync_worker.status().state == WorkerState::PausedAccountMismatch
        }),
        "worker must pause immediately on sign-out notification"
    );

    // Destination paused in SQLite and binding_epoch incremented!
    let dest_row = load_destination(&core.db, &token.destination).unwrap().unwrap();
    assert_eq!(dest_row.status, DestinationStatus::PausedAccountMismatch);
    assert!(!dest_row.is_active);
    assert!(dest_row.binding_epoch > token.binding_epoch);

    // Stale remote callbacks for the old session are rejected before commit or host dispatch!
    let events_before_stale = host.events().len();
    assert!(!core.sync_worker.handle_remote_notification_for_session(session_gen));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(host.events().len(), events_before_stale);

    // Signing into a DIFFERENT account cannot resume the old destination.
    backend.set_account(Some(tok_beta.clone()));
    assert_eq!(
        resume_icloud_if_same_account(&core.db, &core.secrets, backend.as_ref(), &token.destination),
        Err(IcloudError::AccountMismatch)
    );

    // Signing back into the ORIGINAL account (even with a 3rd archive nonce) resumes cleanly!
    backend.set_account(Some(SimulatedAccountToken::new("apple-acct-alpha-secret", 777)));
    let resumed_tok =
        resume_icloud_if_same_account(&core.db, &core.secrets, backend.as_ref(), &token.destination)
            .unwrap();
    assert!(resumed_tok.binding_epoch > dest_row.binding_epoch);

    // Now switch to DIFFERENT account -> must pause first and require explicit AccountSwitchConfirmation!
    backend.set_account(Some(tok_beta.clone()));
    assert_eq!(
        verify_or_pause_bound_account(
            &core.db,
            &core.secrets,
            backend.as_ref(),
            &resumed_tok.destination,
        )
        .unwrap(),
        AccountVerification::MismatchedAccount
    );

    // Wrong previous_account_id rejected.
    let live_beta = backend.current_account_token().unwrap().unwrap();
    let bad_confirm = AccountSwitchConfirmation::new(
        "wrong-prev-id",
        Arc::clone(&live_beta),
        lib_id("lib-acct-beta"),
        PROVIDER_MANAGED_DISCLOSURE_ID,
    )
    .unwrap();
    assert_eq!(
        confirm_icloud_account_switch(
            &core.db,
            &core.secrets,
            backend.as_ref(),
            false,
            &consent_ok(),
            &bad_confirm,
            &resumed_tok.destination,
            lib_id("lib-acct-beta"),
        )
        .unwrap_err(),
        IcloudError::AccountSwitchConfirmationRequired
    );

    // Explicit valid confirmation binds fresh opaque account ID without touching old queue.
    let good_confirm = AccountSwitchConfirmation::new(
        resumed_tok.destination.account_id.clone(),
        live_beta,
        lib_id("lib-acct-beta"),
        PROVIDER_MANAGED_DISCLOSURE_ID,
    )
    .unwrap();
    let (new_tok, _, _) = confirm_icloud_account_switch(
        &core.db,
        &core.secrets,
        backend.as_ref(),
        false,
        &consent_ok(),
        &good_confirm,
        &resumed_tok.destination,
        lib_id("lib-acct-beta"),
    )
    .unwrap();
    assert_ne!(new_tok.destination.account_id, resumed_tok.destination.account_id);

    // Privacy & redaction audit across status, IPC events, SQLite columns, and errors.
    let container_str = shared.container_root().to_string_lossy().to_string();
    let forbidden = [
        container_str.as_str(),
        "/Users/",
        "Mobile Documents",
        "apple-acct-alpha-secret",
        "apple-acct-beta-secret",
        "sim-token:",
    ];
    let status_json = serde_json::to_string(&core.sync_worker.status()).unwrap();
    assert_string_redacted("SyncWorkerStatus", &status_json, &forbidden);
    for (ev_name, payload) in host.events() {
        let s = serde_json::to_string(&payload).unwrap();
        assert_string_redacted(&format!("IPC event {ev_name}"), &s, &forbidden);
    }
    if let Some(reason) = dest_row.pause_reason {
        assert_string_redacted("pause_reason", &reason, &forbidden);
    }
    if let Ok(Some(rec_state)) = load_reconcile_state(&core.db, &token.destination) {
        if let Some(err) = rec_state.last_error {
            assert_string_redacted("last_error", &err, &forbidden);
        }
    }

    core.shutdown();
    assert_eq!(backend.active_observer_count(), 0);
}

// =============================================================================
// 7. Sibling Library Discovery (Simultaneous Creation) & Mixed-Mode Fail-Closed
// =============================================================================

#[test]
fn sibling_library_discovery_simultaneous_creation_and_mixed_mode_fail_closed() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let tok = SimulatedAccountToken::new("acct-sib", 1);
    let backend_a = shared.device_backend(Some(tok.clone()));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-sib", 2)));

    let lib_a = lib_id("lib-sim-a");
    let lib_b = lib_id("lib-sim-b");

    let (core_a, _) = boot_test_core(&dir.path().join("core-a"));
    let (core_b, _) = boot_test_core(&dir.path().join("core-b"));

    let (token_a, bound_a, root_a) = capture_and_bind(&core_a.db, &core_a.secrets, backend_a.as_ref(), lib_a.clone());
    let (token_b, bound_b, root_b) = capture_and_bind(&core_b.db, &core_b.secrets, backend_b.as_ref(), lib_b.clone());

    // Both Macs simultaneously create books in their own independent libraries!
    seed_book_with_files(
        &core_a.db,
        "book-from-a",
        BookFormat::Epub,
        "Mac A Book",
        "Author A",
        b"PK\x03\x04mac-a-only",
        None,
        10,
        None,
    );
    seed_book_with_files(
        &core_b.db,
        "book-from-b",
        BookFormat::Epub,
        "Mac B Book",
        "Author B",
        b"PK\x03\x04mac-b-only",
        None,
        20,
        None,
    );

    let prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a,
        lib_a.clone(),
        bound_a,
        dir.path().join("stage-a"),
    );
    let prov_b = build_provider(
        Arc::clone(&backend_b),
        root_b,
        lib_b.clone(),
        bound_b,
        dir.path().join("stage-b"),
    );

    core_a
        .sync_worker
        .attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a,
            default_fast_worker_config(),
        )
        .unwrap();
    core_b
        .sync_worker
        .attach(
            token_b.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_b,
            default_fast_worker_config(),
        )
        .unwrap();

    // First verify the sibling gate: once Mac A publishes `lib-sim-a`, Mac B
    // (seeing `lib-sim-a` already in the container) MUST stop outbound writes
    // instead of creating `lib-sim-b`, and report `AmbiguousSiblings`!
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
    let FlushOutcome::Completed(st_b_blocked) =
        core_b.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("flush B blocked failed");
    };
    assert_eq!(st_b_blocked.state, WorkerState::AmbiguousSiblings);
    assert_eq!(st_b_blocked.sibling_library_ids, vec!["lib-sim-a".to_string()]);
    assert!(!st_b_blocked.verified_complete);
    assert!(st_b_blocked.last_verified_sync_at.is_none());
    assert!(
        !shared
            .container_root()
            .join("Documents/v2/libraries/lib-sim-b")
            .exists(),
        "sibling gate must prevent Mac B from writing lib-sim-b once lib-sim-a is visible"
    );

    // Now simulate true simultaneous offline/partitioned creation: hide
    // `lib-sim-a` while Mac B publishes `lib-sim-b`, then restore `lib-sim-a`
    // before confirmation so both libraries appear together in iCloud!
    let lib_a_dir = shared.container_root().join("Documents/v2/libraries/lib-sim-a");
    let lib_a_stash = dir.path().join("lib-sim-a-stash");
    fs::rename(&lib_a_dir, &lib_a_stash).unwrap();
    let _ = core_b.sync_worker.flush_now(Duration::from_secs(3), false);
    fs::rename(&lib_a_stash, &lib_a_dir).unwrap();
    shared.confirm_all_staged_uploads();

    let FlushOutcome::Completed(st_a) = core_a.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("flush A failed");
    };
    let FlushOutcome::Completed(st_b) = core_b.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("flush B failed");
    };

    // Both sides MUST discover the sibling, report ambiguity, NEVER auto-join,
    // and NEVER claim verified_complete or advance last_verified_sync_at!
    assert_eq!(st_a.state, WorkerState::AmbiguousSiblings);
    assert_eq!(st_a.sibling_library_ids, vec!["lib-sim-b".to_string()]);
    assert!(!st_a.verified_complete);
    assert!(st_a.last_verified_sync_at.is_none());

    assert_eq!(st_b.state, WorkerState::AmbiguousSiblings);
    assert_eq!(st_b.sibling_library_ids, vec!["lib-sim-a".to_string()]);
    assert!(!st_b.verified_complete);
    assert!(st_b.last_verified_sync_at.is_none());

    // Neither library merged the other's books!
    assert_eq!(books::query_books(&core_a.db, None, None, None, None, 50).unwrap().total, 1);
    assert_eq!(books::query_books(&core_b.db, None, None, None, None, 50).unwrap().total, 1);

    // Mixed-mode fail-closed: inject an `unencrypted_test_draft` remote manifest
    // into `lib-sim-a` -> worker pauses with PausedUnsupported and zero fallback!
    let peer_writer = WriterId::parse("7fffffff-0000-4000-8000-000000000099").unwrap();
    let draft_rep = Replica::new(peer_writer, 0, ReplicaState::new()).unwrap();
    let draft_enc = encode_writer_generation_with_mode(
        &lib_a,
        peer_writer,
        1,
        draft_rep.state(),
        ProtectionMode::UnencryptedTestDraft,
    )
    .unwrap();
    let draft_path = shared
        .container_root()
        .join("Documents")
        .join(draft_enc.manifest_key.as_str());
    fs::create_dir_all(draft_path.parent().unwrap()).unwrap();
    fs::write(&draft_path, &draft_enc.manifest_bytes).unwrap();
    shared.confirm_upload(&draft_enc.manifest_key);

    let FlushOutcome::Completed(st_a_mixed) =
        core_a.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("flush A mixed mode failed");
    };
    assert_eq!(st_a_mixed.state, WorkerState::PausedUnsupported);
    assert_eq!(
        load_destination(&core_a.db, &token_a.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::PausedUnsupported
    );

    core_a.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 8. Two Real SQLite Libraries: Bidirectional EPUB, PDF, Notes & Covers
// =============================================================================

#[test]
fn two_real_sqlite_libraries_bidirectional_epub_pdf_notes_and_covers() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-bidir-01");
    let backend_a = shared.device_backend(Some(SimulatedAccountToken::new("acct-bidir", 1)));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-bidir", 2)));

    let (core_a, host_a) = boot_test_core(&dir.path().join("mac-a"));
    let (core_b, host_b) = boot_test_core(&dir.path().join("mac-b"));
    assert_ne!(core_a.device.device_uuid, core_b.device.device_uuid);

    let (token_a, bound_a, root_a) = capture_and_bind(&core_a.db, &core_a.secrets, backend_a.as_ref(), lib.clone());
    let (token_b, bound_b, root_b) = capture_and_bind(&core_b.db, &core_b.secrets, backend_b.as_ref(), lib.clone());

    let prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a,
        lib.clone(),
        bound_a,
        dir.path().join("stage-a"),
    );
    let prov_b = build_provider(
        Arc::clone(&backend_b),
        root_b,
        lib.clone(),
        bound_b,
        dir.path().join("stage-b"),
    );

    core_a
        .sync_worker
        .attach(
            token_a,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a,
            default_fast_worker_config(),
        )
        .unwrap();
    core_b
        .sync_worker
        .attach(
            token_b,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_b,
            default_fast_worker_config(),
        )
        .unwrap();

    // Direction A -> B: EPUB (with cover + highlight note) + PDF.
    let epub_a = b"PK\x03\x04mac-a-epub-content-12345";
    let cover_a = make_png_cover(40, 80, 120);
    let pdf_a = b"%PDF-1.7\n%mac-a-pdf-content-98765";
    let (epub_a_digest, cover_a_digest) = seed_book_with_files(
        &core_a.db,
        "book-a-epub",
        BookFormat::Epub,
        "Mac A EPUB",
        "Author A",
        epub_a,
        Some(&cover_a),
        25,
        Some("epubcfi(/6/4!/4/2)"),
    );
    let (pdf_a_digest, _) = seed_book_with_files(
        &core_a.db,
        "book-a-pdf",
        BookFormat::Pdf,
        "Mac A PDF",
        "Author PDF",
        pdf_a,
        None,
        12,
        Some("pdf:v1:p2:10,20,300,40"),
    );
    let hl_a = bookmarks::do_add_highlight(
        "book-a-epub",
        "epubcfi(/6/4!/4/2/1:0,/4/2/1:15)",
        Some("yellow"),
        Some("Initial note from Mac A"),
        Some("Quoted EPUB text"),
        &core_a.db,
    )
    .unwrap();

    // Publish on Mac A (stage -> confirm -> verify).
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
    shared.confirm_all_staged_uploads();
    let FlushOutcome::Completed(st_a1) = core_a.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("A flush failed");
    };
    assert!(st_a1.verified_complete);

    // Notify Mac B via active observer -> verify exact records & digests!
    host_b.clear();
    backend_b.fire_remote_change();
    assert!(
        wait_until(Duration::from_secs(3), || {
            core_b.sync_worker.status().verified_complete
                && books::query_books(&core_b.db, None, None, None, None, 50)
                    .map(|q| q.total == 2)
                    .unwrap_or(false)
        }),
        "Mac B should converge both books from remote notification"
    );
    assert!(
        host_b.count_event(SYNC_LIBRARY_UPDATED_EVENT) >= 1,
        "Mac B must emit sync:library-updated with AffectedIds"
    );
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(core_b.db.resolve_path("books/book-a-epub.epub")).unwrap()),
        epub_a_digest
    );
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(core_b.db.resolve_path("books/book-a-pdf.pdf")).unwrap()),
        pdf_a_digest
    );
    let b_cover: Vec<u8> = core_b
        .db
        .reader()
        .query_row("SELECT cover_data FROM books WHERE id = 'book-a-epub'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(Sha256Digest::from_bytes(&b_cover), cover_a_digest.unwrap());
    let b_hls = bookmarks::query_highlights(&core_b.db, "book-a-epub").unwrap();
    assert_eq!(b_hls.len(), 1);
    assert_eq!(b_hls[0].id, hl_a.id);
    assert_eq!(b_hls[0].note.as_deref(), Some("Initial note from Mac A"));

    // Direction B -> A: Mac B imports a new EPUB + cover AND a new PDF + cover,
    // edits Mac A's PDF progress, and updates the highlight note!
    let epub_b = b"PK\x03\x04mac-b-second-epub-content";
    let cover_b = make_png_cover(210, 60, 30);
    let pdf_b = b"%PDF-1.7\n%mac-b-reverse-pdf-content-54321";
    let cover_pdf_b = make_png_cover(15, 190, 95);
    let (epub_b_digest, cover_b_digest) = seed_book_with_files(
        &core_b.db,
        "book-b-epub",
        BookFormat::Epub,
        "Mac B EPUB",
        "Author B",
        epub_b,
        Some(&cover_b),
        5,
        Some("epubcfi(/6/2!/4/2)"),
    );
    let (pdf_b_digest, cover_pdf_b_digest) = seed_book_with_files(
        &core_b.db,
        "book-b-pdf",
        BookFormat::Pdf,
        "Mac B PDF",
        "Author B PDF",
        pdf_b,
        Some(&cover_pdf_b),
        42,
        Some("pdf:v1:p7:12,24,280,55"),
    );
    books::do_update_reading_progress(
        "book-a-pdf",
        68,
        Some("pdf:v1:p19:50,60,400,80"),
        &core_b.db,
    )
    .unwrap();
    bookmarks::do_update_highlight_color(&hl_a.id, "blue", &core_b.db).unwrap();
    bookmarks::do_update_highlight_note(&hl_a.id, "Updated note from Mac B", &core_b.db).unwrap();

    let _ = core_b.sync_worker.flush_now(Duration::from_secs(3), false);
    shared.confirm_all_staged_uploads();
    let FlushOutcome::Completed(st_b2) = core_b.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("B flush failed");
    };
    assert!(st_b2.verified_complete);

    let passes_a_before = core_a.sync_worker.status().completed_passes;
    host_a.clear();
    backend_a.fire_remote_change();
    assert!(
        wait_until(Duration::from_secs(3), || {
            core_a.sync_worker.status().completed_passes > passes_a_before
                && books::query_books(&core_a.db, None, None, None, None, 50)
                    .map(|q| q.total == 4)
                    .unwrap_or(false)
                && core_a.sync_worker.status().verified_complete
        }),
        "Mac A should converge Mac B's EPUB, PDF, covers, PDF progress, and highlight note"
    );
    assert!(host_a.count_event(SYNC_LIBRARY_UPDATED_EVENT) >= 1);
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(core_a.db.resolve_path("books/book-b-epub.epub")).unwrap()),
        epub_b_digest
    );
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(core_a.db.resolve_path("books/book-b-pdf.pdf")).unwrap()),
        pdf_b_digest
    );
    let a_cover_b: Vec<u8> = core_a
        .db
        .reader()
        .query_row("SELECT cover_data FROM books WHERE id = 'book-b-epub'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(Sha256Digest::from_bytes(&a_cover_b), cover_b_digest.unwrap());
    let a_cover_pdf_b: Vec<u8> = core_a
        .db
        .reader()
        .query_row("SELECT cover_data FROM books WHERE id = 'book-b-pdf'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        Sha256Digest::from_bytes(&a_cover_pdf_b),
        cover_pdf_b_digest.unwrap()
    );
    let (pdf_b_prog, pdf_b_cfi): (i64, Option<String>) = core_a
        .db
        .reader()
        .query_row(
            "SELECT progress, current_cfi FROM books WHERE id = 'book-b-pdf'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pdf_b_prog, 42);
    assert_eq!(pdf_b_cfi.as_deref(), Some("pdf:v1:p7:12,24,280,55"));
    let (pdf_prog, pdf_cfi): (i64, Option<String>) = core_a
        .db
        .reader()
        .query_row(
            "SELECT progress, current_cfi FROM books WHERE id = 'book-a-pdf'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pdf_prog, 68);
    assert_eq!(pdf_cfi.as_deref(), Some("pdf:v1:p19:50,60,400,80"));
    let a_hls = bookmarks::query_highlights(&core_a.db, "book-a-epub").unwrap();
    assert_eq!(a_hls[0].color, "blue");
    assert_eq!(a_hls[0].note.as_deref(), Some("Updated note from Mac B"));

    core_a.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 9. Worker Lifecycle: Coalescing, Manual Flush, Resume, Periodic, MCP Notify +
//    Lost MCP Recovery, No Echo Loops, No Concurrent Passes, No DB Lock Waits,
//    Immediate Quit Durability, Bounded Shutdown & Disconnect
// =============================================================================

/// Wrapper provider that lets a test pause inside `list_prefix` on a barrier
/// to prove (a) DB reads/writes on `Core` never block during provider I/O, and
/// (b) `shutdown(timeout)` returns `ShutdownOutcome::TimedOut` within bound.
struct BarrierWorkerProvider {
    inner: IcloudProvider<InjectedIcloudBackend>,
    block_list: Arc<AtomicBool>,
    entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release_barrier: Arc<Barrier>,
    put_counter: Arc<AtomicUsize>,
}

impl SyncObjectProvider for BarrierWorkerProvider {
    fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
        self.put_counter.fetch_add(1, Ordering::AcqRel);
        self.inner.put_immutable(key, bytes)
    }

    fn put_immutable_file(
        &mut self,
        key: &ObjectKey,
        path: &Path,
        expected: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        self.put_counter.fetch_add(1, Ordering::AcqRel);
        self.inner.put_immutable_file(key, path, expected)
    }

    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
        self.inner.confirmation_status(key)
    }

    fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
        self.inner.head(key)
    }

    fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
        self.inner.get(key)
    }

    fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
        self.inner.get_to_file(key, dest)
    }

    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
        if self.block_list.swap(false, Ordering::AcqRel) {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            self.release_barrier.wait();
        }
        self.inner.list_prefix(prefix)
    }

    fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
        self.inner.delete(key)
    }

    fn verify_complete_writer_manifest_coverage(
        &self,
        writer_prefix: &str,
        visible_confirmed_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
        accounted_staged_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
    ) -> ProviderResult<bool> {
        self.inner.verify_complete_writer_manifest_coverage(
            writer_prefix,
            visible_confirmed_manifests,
            accounted_staged_manifests,
        )
    }

    fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
        self.inner.has_unresolved_placeholders(library_prefix)
    }

    fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
        self.inner.unresolved_discovery_reason(library_prefix)
    }

    fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
        self.inner.discover_sibling_libraries()
    }
}

impl SyncWorkerProvider for BarrierWorkerProvider {
    fn provider_name(&self) -> &'static str {
        self.inner.provider_name()
    }

    fn bound_library_id(&self) -> &LibraryId {
        self.inner.bound_library_id()
    }

    fn is_native_production_backend(&self) -> bool {
        self.inner.is_native_production_backend()
    }

    fn verify_account_live(&self) -> Result<(), IcloudError> {
        self.inner.verify_account_live()
    }

    fn cancellation_flag(&self) -> Arc<AtomicBool> {
        self.inner.cancellation_flag()
    }

    fn cancel_transfers(&self) {
        self.inner.cancel_transfers();
    }

    fn reset_cancellation(&self) {
        self.inner.reset_cancellation();
    }

    fn set_force_download_retry(&self, force: bool) {
        self.inner.set_force_download_retry(force);
    }

    fn account_checker(
        &self,
    ) -> Arc<dyn Fn() -> Result<AccountVerification, IcloudError> + Send + Sync> {
        self.inner.account_checker()
    }

    fn start_system_observers(
        &self,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
        self.inner
            .start_system_observers(on_account_change, on_remote_change)
    }

    fn verify_or_pause_account_in_db(
        &self,
        db: &Db,
        secrets: &Secrets,
        token: &BindingToken,
    ) -> Result<AccountVerification, IcloudError> {
        self.inner.verify_or_pause_account_in_db(db, secrets, token)
    }
}

#[test]
fn worker_lifecycle_coalescing_mcp_no_echo_no_db_lock_immediate_quit_and_bounded_shutdown() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-life-01");
    let backend_a = shared.device_backend(Some(SimulatedAccountToken::new("acct-life", 1)));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-life", 2)));

    let core_a_dir = dir.path().join("core-a");
    let (core_a, host_a) = boot_test_core(&core_a_dir);
    let (core_b, _host_b) = boot_test_core(&dir.path().join("core-b"));

    let (token_a, bound_a, root_a) = capture_and_bind(&core_a.db, &core_a.secrets, backend_a.as_ref(), lib.clone());
    let (token_b, bound_b, root_b) = capture_and_bind(&core_b.db, &core_b.secrets, backend_b.as_ref(), lib.clone());

    seed_book_with_files(
        &core_a.db,
        "book-life-1",
        BookFormat::Epub,
        "Lifecycle Book",
        "Author L",
        b"PK\x03\x04lifecycle-book",
        None,
        5,
        Some("epubcfi(/6/2!/4/0)"),
    );

    let put_counter_a = Arc::new(AtomicUsize::new(0));
    let block_list_a = Arc::new(AtomicBool::new(false));
    let (entered_tx_a, entered_rx_a) = std::sync::mpsc::channel();
    let release_barrier_a = Arc::new(Barrier::new(2));
    let prov_a = BarrierWorkerProvider {
        inner: build_provider(
            Arc::clone(&backend_a),
            root_a.clone(),
            lib.clone(),
            bound_a,
            dir.path().join("stage-a"),
        ),
        block_list: Arc::clone(&block_list_a),
        entered_tx: Mutex::new(Some(entered_tx_a)),
        release_barrier: Arc::clone(&release_barrier_a),
        put_counter: Arc::clone(&put_counter_a),
    };

    let put_counter_b = Arc::new(AtomicUsize::new(0));
    let prov_b = BarrierWorkerProvider {
        inner: build_provider(
            Arc::clone(&backend_b),
            root_b,
            lib.clone(),
            bound_b,
            dir.path().join("stage-b"),
        ),
        block_list: Arc::new(AtomicBool::new(false)),
        entered_tx: Mutex::new(None),
        release_barrier: Arc::new(Barrier::new(2)),
        put_counter: Arc::clone(&put_counter_b),
    };

    // Attach A with launch pass + short debounce (120ms) & max_delay (300ms) & periodic (250ms).
    core_a
        .sync_worker
        .attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a,
            SyncWorkerConfig {
                local_edit_debounce: Duration::from_millis(120),
                local_edit_max_delay: Duration::from_millis(300),
                periodic_interval: Duration::from_secs(60),
                shutdown_timeout: Duration::from_secs(2),
                run_launch_pass: true,
            },
        )
        .unwrap();
    // Wait for Launch pass to stage Gen 1.
    assert!(wait_until(Duration::from_secs(3), || {
        core_a.sync_worker.status().completed_passes >= 1
    }));
    shared.confirm_all_staged_uploads();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
    assert!(core_a.sync_worker.status().verified_complete);

    // 1. Rapid edit coalescing: 8 page turns in <30ms coalesce into ONE published generation!
    let passes_before_burst = core_a.sync_worker.status().completed_passes;
    let puts_before_burst = put_counter_a.load(Ordering::Acquire);
    for p in 11..=18i32 {
        books::do_update_reading_progress(
            "book-life-1",
            p,
            Some(&format!("epubcfi(/6/2!/4/{p})")),
            &core_a.db,
        )
        .unwrap();
    }
    assert!(wait_until(Duration::from_secs(2), || {
        core_a.sync_worker.status().completed_passes > passes_before_burst
    }));
    // Exactly 2 PUTs (1 reading_state chunk + 1 manifest), NOT 8*2 = 16!
    assert_eq!(
        put_counter_a.load(Ordering::Acquire) - puts_before_burst,
        2,
        "8 rapid edits must coalesce into 1 published generation (2 PUTs)"
    );
    shared.confirm_all_staged_uploads();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);

    // 2. Host resume trigger runs a Resume pass.
    let passes_before_resume = core_a.sync_worker.status().completed_passes;
    core_a.notify_host_resume();
    assert!(wait_until(Duration::from_secs(2), || {
        core_a.sync_worker.status().completed_passes > passes_before_resume
    }));
    assert_eq!(
        core_a.sync_worker.status().last_trigger.as_deref(),
        Some("resume")
    );

    // 3. No echo loops on Mac B: B receives A's updates and triggers ZERO re-publish PUTs!
    core_b
        .sync_worker
        .attach(
            token_b.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_b,
            SyncWorkerConfig {
                local_edit_debounce: Duration::from_millis(60),
                local_edit_max_delay: Duration::from_millis(150),
                periodic_interval: Duration::from_secs(60),
                shutdown_timeout: Duration::from_secs(2),
                run_launch_pass: true,
            },
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        core_b.sync_worker.status().verified_complete
            && books::query_books(&core_b.db, None, None, None, None, 50)
                .map(|q| q.total == 1)
                .unwrap_or(false)
    }));
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        put_counter_b.load(Ordering::Acquire),
        0,
        "receiving remote updates must NEVER trigger an echo re-publish loop"
    );
    let b_prog: i64 = core_b
        .db
        .reader()
        .query_row("SELECT progress FROM books WHERE id = 'book-life-1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(b_prog, 18);

    // 4. Standalone MCP `.mcp-notify` wake + lost `.mcp-notify` recovery via
    //    independent SQLite connection (simulating standalone `quill-mcp` write
    //    when its `.mcp-notify` file notification was lost)!
    let mcp_bookmark_id = {
        let ext_db = Db::open_readwrite(&core_a.db.data_dir.join("quill.db")).unwrap();
        let bm = bookmarks::do_add_bookmark(
            "book-life-1",
            "epubcfi(/6/2!/4/99)",
            Some("MCP Bookmark"),
            &ext_db,
        )
        .unwrap();
        bm.id
    };
    // Intentionally DO NOT touch `.mcp-notify` first -> manual/periodic sweep STILL discovers & publishes it!
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
    shared.confirm_all_staged_uploads();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
    backend_b.fire_remote_change();
    assert!(wait_until(Duration::from_secs(3), || {
        core_b
            .db
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM bookmarks WHERE id = ?1",
                params![mcp_bookmark_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            == 1
    }));

    // Live `.mcp-notify` JSON sentinel write triggers `McpNotify` pass!
    let passes_before_mcp = core_a.sync_worker.status().completed_passes;
    fs::write(
        core_a.local_dir.join(".mcp-notify"),
        br#"{"domain":"books","ts":1700010000000}"#,
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        core_a.sync_worker.status().completed_passes > passes_before_mcp
    }));

    // 5. No concurrent passes under a trigger storm.
    for _ in 0..10 {
        core_a.notify_host_resume();
        core_a.sync_worker.notify_local_edit();
        core_a.sync_worker.notify_mcp_change();
        core_a.sync_worker.trigger_manual_sync();
        backend_a.fire_remote_change();
    }
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
    assert_eq!(core_a.sync_worker.peak_concurrent_passes(), 1);

    // 6. No UI or DB lock waits around provider I/O + bounded shutdown when provider hangs!
    block_list_a.store(true, Ordering::Release);
    core_a.sync_worker.trigger_manual_sync();
    entered_rx_a
        .recv_timeout(Duration::from_secs(2))
        .expect("worker must enter blocked provider I/O");

    // WHILE worker is blocked inside provider I/O, DB reads & writes complete immediately!
    let db_op_start = Instant::now();
    assert_eq!(
        books::query_books(&core_a.db, None, None, None, None, 50)
            .unwrap()
            .total,
        1
    );
    books::do_update_reading_progress(
        "book-life-1",
        77,
        Some("epubcfi(/6/2!/4/77)"),
        &core_a.db,
    )
    .unwrap();
    assert!(
        db_op_start.elapsed() < Duration::from_millis(400),
        "DB reads/writes must NEVER wait on provider I/O"
    );

    // Bounded shutdown returns TimedOut promptly while provider I/O is stuck,
    // and unblocking afterward emits ZERO post-shutdown host events!
    let shutdown_start = Instant::now();
    let outcome = core_a.sync_worker.shutdown(Duration::from_millis(120));
    let shutdown_elapsed = shutdown_start.elapsed();
    assert_eq!(outcome, ShutdownOutcome::TimedOut);
    assert!(
        shutdown_elapsed < Duration::from_millis(600),
        "shutdown must stay strictly bounded, took {shutdown_elapsed:?}"
    );
    assert_eq!(backend_a.active_observer_count(), 0);

    let events_at_shutdown = host_a.events().len();
    release_barrier_a.wait();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        host_a.events().len(),
        events_at_shutdown,
        "stale worker finishing after shutdown timeout must emit ZERO host events"
    );

    // 7. Immediate quit durability: local progress 77 written before debounce/shutdown
    //    survives restart and converges to Mac B once reopened!
    core_a.shutdown();
    let (core_a2, _) = boot_test_core(&core_a_dir);
    let persisted_prog: i64 = core_a2
        .db
        .reader()
        .query_row("SELECT progress FROM books WHERE id = 'book-life-1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(persisted_prog, 77, "final local reading position must survive immediate quit");

    let prov_a2 = build_provider(
        Arc::clone(&backend_a),
        root_a,
        lib.clone(),
        Arc::new(SimulatedAccountToken::new("acct-life", 55)),
        dir.path().join("stage-a2"),
    );
    core_a2
        .sync_worker
        .attach(
            token_a,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a2,
            SyncWorkerConfig {
                local_edit_debounce: Duration::from_secs(30),
                local_edit_max_delay: Duration::from_secs(60),
                periodic_interval: Duration::from_millis(80),
                shutdown_timeout: Duration::from_secs(2),
                run_launch_pass: false,
            },
        )
        .unwrap();

    // Also prove periodic timer fires within ~80ms and manual flush bypasses 30s debounce!
    let flush_start = Instant::now();
    let _ = core_a2.sync_worker.flush_now(Duration::from_secs(3), false);
    assert!(
        flush_start.elapsed() < Duration::from_secs(2),
        "manual flush must bypass 30s debounce"
    );
    shared.confirm_all_staged_uploads();
    let _ = core_a2.sync_worker.flush_now(Duration::from_secs(3), false);
    backend_b.fire_remote_change();
    assert!(wait_until(Duration::from_secs(3), || {
        core_b
            .db
            .reader()
            .query_row("SELECT progress FROM books WHERE id = 'book-life-1'", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            == 77
    }));

    // Verify periodic trigger actually runs on schedule.
    let passes_before_periodic = core_a2.sync_worker.status().completed_passes;
    assert!(wait_until(Duration::from_secs(2), || {
        core_a2.sync_worker.status().completed_passes > passes_before_periodic
            && core_a2.sync_worker.status().last_trigger.as_deref() == Some("periodic")
    }));

    // 8. Disconnect cleanly tears down observers, marks disconnected, and preserves local library.
    let disc = core_a2.sync_worker.disconnect(Duration::from_secs(2)).unwrap();
    assert_eq!(disc, ShutdownOutcome::Clean);
    assert_eq!(core_a2.sync_worker.status().state, WorkerState::Disconnected);
    assert_eq!(backend_a.active_observer_count(), 0);
    assert_eq!(
        books::query_books(&core_a2.db, None, None, None, None, 50)
            .unwrap()
            .total,
        1
    );

    core_a2.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 10. 359-Synthetic-Books Benchmark (`provider_managed` / `Production` over
//     `IcloudProvider<InjectedIcloudBackend>` + `SyncWorker`)
// =============================================================================

fn seed_359_synthetic_books_m4b(db: &Db) -> (String, String) {
    let books_dir = db.data_dir.join("books");
    fs::create_dir_all(&books_dir).unwrap();

    struct SyntheticBook {
        id: String,
        title: String,
        author: String,
        rel_path: String,
        format: BookFormat,
        file_ref: crate::sync::merge::ContentRef,
        cover_bytes: Vec<u8>,
        cover_ref: crate::sync::merge::ContentRef,
    }

    let mut prepared = Vec::with_capacity(359);
    for i in 0..359u32 {
        let id = format!("book-{i:03}");
        let is_pdf = i % 5 == 0;
        let (format, ext, body) = if is_pdf {
            (
                BookFormat::Pdf,
                "pdf",
                format!(
                    "%PDF-1.4\n% synthetic book {i:03} padding {}\n%%EOF\n",
                    "x".repeat(512)
                )
                .into_bytes(),
            )
        } else {
            (
                BookFormat::Epub,
                "epub",
                format!("PK\x03\x04synthetic-epub-book-{i:03}-payload-{}", "y".repeat(512))
                    .into_bytes(),
            )
        };
        let rel_path = format!("books/{id}.{ext}");
        fs::write(db.resolve_path(&rel_path), &body).unwrap();
        let file_ref = content_ref_from_bytes(&body, book_media_type(format)).unwrap();

        let cover_bytes = make_png_cover(
            (i % 256) as u8,
            ((i / 256) as u8).saturating_mul(100).wrapping_add(30),
            ((i * 37) % 256) as u8,
        );
        let cover_ref = cover_ref_from_bytes(Some(&cover_bytes))
            .unwrap()
            .expect("cover ref");

        prepared.push(SyntheticBook {
            id,
            title: format!("Synthetic Book {i:03}"),
            author: format!("Author {:02}", i % 30),
            rel_path,
            format,
            file_ref,
            cover_bytes,
            cover_ref,
        });
    }

    let base_ts = 1_700_000_000_000i64;
    let first_book_id = prepared[0].id.clone();
    let target_hl_id = "hl-bench-000".to_string();

    with_synced_tx(db, |tx, ctx| {
        let col_id = "col-bench-all";
        tx.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at)
             VALUES (?1, 'Benchmark Shelf', 0, ?2, ?2)",
            params![col_id, base_ts],
        )?;
        ctx.record_collection_created(tx, col_id, "Benchmark Shelf", 0, base_ts)?;

        for (idx, b) in prepared.iter().enumerate() {
            let ts = base_ts + idx as i64;
            tx.execute(
                "INSERT INTO books
                   (id, title, author, description, cover_path, file_path, format, genre,
                    pages, status, progress, current_cfi, created_at, updated_at, cover_data)
                 VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, 'fiction', NULL, 'reading', 10, ?6, ?7, ?7, ?8)",
                params![
                    b.id,
                    b.title,
                    b.author,
                    b.rel_path,
                    b.format.as_str(),
                    format!("epubcfi(/6/2!/{idx})"),
                    ts,
                    b.cover_bytes.as_slice(),
                ],
            )?;
            let pos = ReadingPosition::new(
                ReadingStatus::Reading,
                10,
                Some(format!("epubcfi(/6/2!/{idx})")),
            )
            .unwrap();
            ctx.record_book_created(
                tx,
                BookCreateInput {
                    id: &b.id,
                    format: b.format,
                    file_ref: b.file_ref.clone(),
                    cover_ref: Some(b.cover_ref.clone()),
                    created_at: ts,
                    title: &b.title,
                    author: &b.author,
                    description: None,
                    genre: Some("fiction"),
                    initial_position: pos,
                },
            )?;

            if idx < 20 {
                let chat_id = format!("chat-bench-{idx:03}");
                let msg_id = format!("msg-bench-{idx:03}");
                tx.execute(
                    "INSERT INTO chats (id, book_id, title, model, pinned, metadata, created_at, updated_at)
                     VALUES (?1, ?2, 'Bench Chat', 'gpt', 0, NULL, ?3, ?3)",
                    params![chat_id, b.id, ts],
                )?;
                ctx.record_chat_created(
                    tx,
                    &chat_id,
                    &b.id,
                    "Bench Chat",
                    Some("gpt"),
                    false,
                    None,
                    ts,
                )?;
                tx.execute(
                    "INSERT INTO chat_messages (id, chat_id, role, content, context, metadata, created_at, updated_at)
                     VALUES (?1, ?2, 'user', 'Summarize chapter 1', NULL, NULL, ?3, ?3)",
                    params![msg_id, chat_id, ts],
                )?;
                ctx.record_chat_message_created(
                    tx,
                    &msg_id,
                    &chat_id,
                    "user",
                    "Summarize chapter 1",
                    None,
                    None,
                    ts,
                )?;
            }
        }

        tx.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at)
             VALUES (?1, ?2, 'epubcfi(/6/2!/4)', 'yellow', 'Initial benchmark note', 'Quoted text', ?3, ?3)",
            params![target_hl_id, first_book_id, base_ts],
        )?;
        ctx.record_highlight_created(
            tx,
            &target_hl_id,
            &first_book_id,
            "epubcfi(/6/2!/4)",
            "yellow",
            Some("Initial benchmark note"),
            Some("Quoted text"),
            base_ts,
        )?;
        Ok(())
    })
    .unwrap();

    (first_book_id, target_hl_id)
}

#[test]
fn benchmark_359_synthetic_books_production_provider_managed_workload() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-bench-359");
    let backend_a = shared.device_backend(Some(SimulatedAccountToken::new("acct-359", 1)));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-359", 2)));
    // Match real `MacOsIcloudBackend` (`native_macos.rs`) and `SyntheticQaIcloudBackend`
    // (`test_harness.rs`), where iCloud listings are non-authoritative for pruning until
    // explicitly toggled below for the authoritative 3-gen prune comparison.
    backend_a.set_authoritative_for_pruning(false);
    backend_b.set_authoritative_for_pruning(false);

    let (core_a, _) = boot_test_core(&dir.path().join("mac-a"));
    let (core_b, _) = boot_test_core(&dir.path().join("mac-b"));

    let (token_a, bound_a, root_a) = capture_and_bind(&core_a.db, &core_a.secrets, backend_a.as_ref(), lib.clone());
    let (token_b, bound_b, root_b) = capture_and_bind(&core_b.db, &core_b.secrets, backend_b.as_ref(), lib.clone());

    let (target_book_id, target_hl_id) = seed_359_synthetic_books_m4b(&core_a.db);

    let mut prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a.clone(),
        lib.clone(),
        Arc::clone(&bound_a),
        dir.path().join("stage-a"),
    );
    let mut prov_b = build_provider(
        Arc::clone(&backend_b),
        root_b.clone(),
        lib.clone(),
        Arc::clone(&bound_b),
        dir.path().join("stage-b"),
    );

    // 0. Initial 359-book seed sync (A publishes -> confirm -> B receives all 359 books + 359 covers).
    let _ = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared.confirm_all_staged_uploads();
    let rep_a_init = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_a_init.verified_complete);
    let init_a = prov_a.metrics();

    #[derive(Default, Debug, Clone)]
    struct BenchStorageBreakdown {
        blobs_count: usize,
        blobs_bytes: u64,
        manifests_count: usize,
        manifests_bytes: u64,
        catalog_count: usize,
        catalog_bytes: u64,
        reading_state_count: usize,
        reading_state_bytes: u64,
        annotations_count: usize,
        annotations_bytes: u64,
        chats_count: usize,
        chats_bytes: u64,
        other_meta_count: usize,
        other_meta_bytes: u64,
    }
    impl BenchStorageBreakdown {
        fn metadata_count(&self) -> usize {
            self.manifests_count
                + self.catalog_count
                + self.reading_state_count
                + self.annotations_count
                + self.chats_count
                + self.other_meta_count
        }
        fn metadata_bytes(&self) -> u64 {
            self.manifests_bytes
                + self.catalog_bytes
                + self.reading_state_bytes
                + self.annotations_bytes
                + self.chats_bytes
                + self.other_meta_bytes
        }
        fn total_count(&self) -> usize {
            self.blobs_count + self.metadata_count()
        }
        fn total_bytes(&self) -> u64 {
            self.blobs_bytes + self.metadata_bytes()
        }
    }
    fn scan_bench_storage(lib_root: &Path) -> BenchStorageBreakdown {
        fn walk(root: &Path, cur: &Path, out: &mut BenchStorageBreakdown) {
            if !cur.exists() {
                return;
            }
            for entry in fs::read_dir(cur).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else if path.is_file() {
                    let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    let len = entry.metadata().unwrap().len();
                    if rel.starts_with("blobs/") {
                        out.blobs_count += 1;
                        out.blobs_bytes += len;
                    } else if rel.contains("/manifests/") {
                        out.manifests_count += 1;
                        out.manifests_bytes += len;
                    } else if rel.contains("/chunks/catalog/") {
                        out.catalog_count += 1;
                        out.catalog_bytes += len;
                    } else if rel.contains("/chunks/reading_state/") {
                        out.reading_state_count += 1;
                        out.reading_state_bytes += len;
                    } else if rel.contains("/chunks/annotations/") {
                        out.annotations_count += 1;
                        out.annotations_bytes += len;
                    } else if rel.contains("/chunks/chats/") {
                        out.chats_count += 1;
                        out.chats_bytes += len;
                    } else {
                        out.other_meta_count += 1;
                        out.other_meta_bytes += len;
                    }
                }
            }
        }
        let mut out = BenchStorageBreakdown::default();
        walk(lib_root, lib_root, &mut out);
        out
    }

    let lib_root = shared
        .container_root()
        .join("Documents/v2/libraries")
        .join(lib.as_str());
    let after_gen1 = scan_bench_storage(&lib_root);
    assert_eq!(after_gen1.blobs_count, 718);
    assert_eq!(after_gen1.manifests_count, 1);

    let rep_b_init = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_init.verified_complete);
    assert_eq!(rep_b_init.downloads.installed_books, 359);
    assert_eq!(rep_b_init.downloads.installed_covers, 359);
    let init_b = prov_b.metrics();

    // 1. Burst of 10 rapid page turns coalesced through SyncWorker!
    // Attach A's worker with 300ms debounce / 2000ms max_delay (wide enough to
    // keep the 10-turn burst coalesced under slow Windows CI SQLite/NTFS load).
    let burst_prov_a = build_provider(
        Arc::clone(&backend_a),
        root_a.clone(),
        lib.clone(),
        Arc::clone(&bound_a),
        dir.path().join("stage-a-burst"),
    );
    let burst_metrics_a = Arc::new(Mutex::new(Vec::<(ObjectKey, u64)>::new()));
    struct MetricsSpyProvider {
        inner: IcloudProvider<InjectedIcloudBackend>,
        puts: Arc<Mutex<Vec<(ObjectKey, u64)>>>,
    }
    impl SyncObjectProvider for MetricsSpyProvider {
        fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
            let res = self.inner.put_immutable(key, bytes)?;
            if matches!(res, PutOutcome::Staged { .. }) {
                self.puts.lock().unwrap().push((key.clone(), bytes.len() as u64));
            }
            Ok(res)
        }
        fn put_immutable_file(
            &mut self,
            key: &ObjectKey,
            path: &Path,
            expected: &ObjectMeta,
        ) -> ProviderResult<PutOutcome> {
            let res = self.inner.put_immutable_file(key, path, expected)?;
            if matches!(res, PutOutcome::Staged { .. }) {
                self.puts
                    .lock()
                    .unwrap()
                    .push((key.clone(), expected.byte_length));
            }
            Ok(res)
        }
        fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
            self.inner.confirmation_status(key)
        }
        fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
            self.inner.head(key)
        }
        fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
            self.inner.get(key)
        }
        fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
            self.inner.get_to_file(key, dest)
        }
        fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
            self.inner.list_prefix(prefix)
        }
        fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
            self.inner.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
        ) -> ProviderResult<bool> {
            self.inner.verify_complete_writer_manifest_coverage(
                writer_prefix,
                visible_confirmed_manifests,
                accounted_staged_manifests,
            )
        }
        fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
            self.inner.has_unresolved_placeholders(library_prefix)
        }
        fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
            self.inner.unresolved_discovery_reason(library_prefix)
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            self.inner.discover_sibling_libraries()
        }
    }
    impl SyncWorkerProvider for MetricsSpyProvider {
        fn provider_name(&self) -> &'static str {
            self.inner.provider_name()
        }
        fn bound_library_id(&self) -> &LibraryId {
            self.inner.bound_library_id()
        }
        fn is_native_production_backend(&self) -> bool {
            self.inner.is_native_production_backend()
        }
        fn verify_account_live(&self) -> Result<(), IcloudError> {
            self.inner.verify_account_live()
        }
        fn cancellation_flag(&self) -> Arc<AtomicBool> {
            self.inner.cancellation_flag()
        }
        fn cancel_transfers(&self) {
            self.inner.cancel_transfers();
        }
        fn reset_cancellation(&self) {
            self.inner.reset_cancellation();
        }
        fn set_force_download_retry(&self, force: bool) {
            self.inner.set_force_download_retry(force);
        }
        fn account_checker(
            &self,
        ) -> Arc<dyn Fn() -> Result<AccountVerification, IcloudError> + Send + Sync> {
            self.inner.account_checker()
        }
        fn start_system_observers(
            &self,
            on_account_change: Arc<dyn Fn() + Send + Sync>,
            on_remote_change: Arc<dyn Fn() + Send + Sync>,
        ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
            self.inner
                .start_system_observers(on_account_change, on_remote_change)
        }
        fn verify_or_pause_account_in_db(
            &self,
            db: &Db,
            secrets: &Secrets,
            token: &BindingToken,
        ) -> Result<AccountVerification, IcloudError> {
            self.inner.verify_or_pause_account_in_db(db, secrets, token)
        }
    }

    core_a
        .sync_worker
        .attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            MetricsSpyProvider {
                inner: burst_prov_a,
                puts: Arc::clone(&burst_metrics_a),
            },
            SyncWorkerConfig {
                local_edit_debounce: Duration::from_millis(300),
                local_edit_max_delay: Duration::from_millis(2_000),
                periodic_interval: Duration::from_secs(60),
                shutdown_timeout: Duration::from_secs(15),
                run_launch_pass: false,
            },
        )
        .unwrap();

    for turn in 1..=10i32 {
        books::do_update_reading_progress(
            &target_book_id,
            10 + turn * 4,
            Some(&format!("epubcfi(/6/2!/burst/{turn})")),
            &core_a.db,
        )
        .unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(30), || {
            core_a.sync_worker.status().completed_passes >= 1
        }),
        "359-book burst debounce pass did not complete within 30s; status={:?}",
        core_a.sync_worker.status()
    );
    shared.confirm_all_staged_uploads();
    let flush_res = core_a.sync_worker.flush_now(Duration::from_secs(30), false);
    assert!(
        matches!(flush_res, FlushOutcome::Completed(_)),
        "359-book confirmation flush must complete without timeout, got {flush_res:?}"
    );
    let post_burst_status = core_a.sync_worker.status();
    assert!(
        post_burst_status.verified_complete,
        "359-book burst pass must verify complete after confirmation, got status={post_burst_status:?} puts={:?}",
        burst_metrics_a.lock().unwrap()
    );
    let burst_puts = burst_metrics_a.lock().unwrap().clone();
    let burst_put_bytes: u64 = burst_puts.iter().map(|(_, b)| *b).sum();
    assert_eq!(burst_puts.len(), 2, "10-turn burst must coalesce into 2 PUTs (reading_state + manifest)");
    assert!(
        burst_puts.iter().all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })),
        "zero unchanged binary uploads on burst"
    );

    // Detach worker cleanly so subsequent isolated/note/idle passes measure direct provider metrics cleanly.
    let _ = core_a.sync_worker.shutdown(Duration::from_secs(15));

    prov_b.reset_metrics();
    let rep_b_burst = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::RemoteNotification,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_burst.verified_complete);
    assert!(rep_b_burst.receive.used_delta_chunk_fast_path);
    let burst_b = prov_b.metrics();
    let (b_burst_prog, b_burst_cfi): (i64, Option<String>) = core_b
        .db
        .reader()
        .query_row(
            "SELECT progress, current_cfi FROM books WHERE id = ?1",
            params![target_book_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(b_burst_prog, 50);
    assert_eq!(b_burst_cfi.as_deref(), Some("epubcfi(/6/2!/burst/10)"));

    // 2. Isolated single page turn on 1 of 359 books.
    prov_a.reset_metrics();
    prov_b.reset_metrics();
    books::do_update_reading_progress(
        &target_book_id,
        62,
        Some("epubcfi(/6/2!/isolated/62)"),
        &core_a.db,
    )
    .unwrap();
    let _ = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared.confirm_all_staged_uploads();
    let rep_a_turn = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_a_turn.verified_complete);
    let turn_a = prov_a.metrics();
    assert_eq!(turn_a.put_requests, 2);
    assert!(turn_a.put_keys.iter().all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })));

    let rep_b_turn = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::RemoteNotification,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_turn.verified_complete);
    assert!(rep_b_turn.receive.used_delta_chunk_fast_path);
    let turn_b = prov_b.metrics();
    assert_eq!(turn_b.get_requests, 2);
    assert!(turn_b.read_keys.iter().all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })));

    // 3. One highlight note edit on 1 of 359 books.
    prov_a.reset_metrics();
    prov_b.reset_metrics();
    bookmarks::do_update_highlight_note(
        &target_hl_id,
        "Updated M4b benchmark highlight note",
        &core_a.db,
    )
    .unwrap();
    let _ = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared.confirm_all_staged_uploads();
    let rep_a_note = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_a_note.verified_complete);
    let note_a = prov_a.metrics();
    assert_eq!(note_a.put_requests, 2);
    assert!(note_a.put_keys.iter().all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })));

    let rep_b_note = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::RemoteNotification,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_note.verified_complete);
    assert!(rep_b_note.receive.used_delta_chunk_fast_path);
    let note_b = prov_b.metrics();
    assert_eq!(note_b.get_requests, 2);
    assert!(note_b.read_keys.iter().all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })));

    // 4. Repeated idle passes (3 consecutive passes on both A and B) -> ZERO PUTs & ZERO GETs!
    prov_a.reset_metrics();
    prov_b.reset_metrics();
    for _ in 0..3 {
        let ra = reconcile(
            &core_a.db,
            &token_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Periodic,
            &ReconcileOptions::default(),
        )
        .unwrap();
        let rb = reconcile(
            &core_b.db,
            &token_b,
            PublicationRuntimeMode::Production,
            &mut prov_b,
            ReconcileTrigger::Periodic,
            &ReconcileOptions::default(),
        )
        .unwrap();
        assert!(ra.verified_complete);
        assert!(rb.verified_complete);
    }
    let idle_a = prov_a.metrics();
    let idle_b = prov_b.metrics();
    let (idle_list_reads_a, idle_list_bytes_a) = prov_a.list_hash_metrics();
    let (idle_list_reads_b, idle_list_bytes_b) = prov_b.list_hash_metrics();
    assert_eq!(idle_a.put_requests, 0);
    assert_eq!(idle_a.put_bytes, 0);
    assert_eq!(idle_a.get_requests, 0);
    assert_eq!(idle_a.get_bytes, 0);
    assert_eq!(idle_b.put_requests, 0);
    assert_eq!(idle_b.put_bytes, 0);
    assert_eq!(idle_b.get_requests, 0);
    assert_eq!(idle_b.get_bytes, 0);

    let turn_breakdown: Vec<String> = turn_a
        .put_keys
        .iter()
        .map(|(k, sz)| format!("{}={sz}B", k.as_str().rsplit('/').next().unwrap_or("obj")))
        .collect();
    let note_breakdown: Vec<String> = note_a
        .put_keys
        .iter()
        .map(|(k, sz)| format!("{}={sz}B", k.as_str().rsplit('/').next().unwrap_or("obj")))
        .collect();

    // 5. M6 extended retention & superseded-generation checks on the exact same
    //    359-synthetic-book workload (512+ B synthetic EPUB/PDF payloads + synthetic PNG covers):
    //    Gen 5 second isolated page turn, Gen 6 delete 1 book + 1 note edit, exact active vs
    //    superseded metadata accounting under macOS non-authoritative listings vs authoritative
    //    3-gen pruning, and 3rd device C join verification.
    prov_a.reset_metrics();
    prov_b.reset_metrics();
    books::do_update_reading_progress(
        &target_book_id,
        66,
        Some("epubcfi(/6/2!/isolated/66)"),
        &core_a.db,
    )
    .unwrap();
    let _ = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared.confirm_all_staged_uploads();
    let rep_a_gen5 = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_a_gen5.verified_complete);
    let gen5_a = prov_a.metrics();
    assert_eq!(gen5_a.put_requests, 2);
    let rep_b_gen5 = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::RemoteNotification,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_gen5.verified_complete);
    assert!(rep_b_gen5.receive.used_delta_chunk_fast_path);
    let gen5_b = prov_b.metrics();
    assert_eq!(gen5_b.get_requests, 2);

    // Gen 6: delete 1 book (`book-358`) + 1 highlight note edit -> catalog + annotations + manifest (3 PUTs).
    prov_a.reset_metrics();
    prov_b.reset_metrics();
    books::do_delete_book("book-358", &core_a.db).unwrap();
    bookmarks::do_update_highlight_note(
        &target_hl_id,
        "Updated M6 benchmark highlight note after delete",
        &core_a.db,
    )
    .unwrap();
    let _ = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared.confirm_all_staged_uploads();
    let rep_a_gen6 = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_a_gen6.verified_complete);
    let gen6_a = prov_a.metrics();
    assert_eq!(gen6_a.put_requests, 3);
    assert!(gen6_a
        .put_keys
        .iter()
        .all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })));

    let rep_b_gen6 = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::RemoteNotification,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_b_gen6.verified_complete);
    let gen6_b = prov_b.metrics();
    assert!(gen6_b
        .read_keys
        .iter()
        .all(|(k, _)| !matches!(k, ObjectKey::Blob { .. })));
    let b_live_books: i64 = core_b
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
        .unwrap();
    assert_eq!(b_live_books, 358);

    // Measure retained storage after Gen 6 under macOS non-authoritative listings
    // (`authoritative_for_pruning = false`, keeping all 6 writer manifests + historical chunks + deleted blobs).
    let after_gen6 = scan_bench_storage(&lib_root);
    assert_eq!(after_gen6.manifests_count, 6);
    assert_eq!(
        after_gen6.blobs_count, 718,
        "shared book & cover blobs remain retained across deletion (no blob GC)"
    );

    // Compute exact latest active Gen 6 metadata bytes directly from Gen 6 manifest + referenced chunks,
    // and cross-check against B's full metadata GET!
    let writer_a = crate::sync::identity::load_local_state(&core_a.db)
        .unwrap()
        .writer_id;
    let m6_key = ObjectKey::manifest(lib.clone(), writer_a, 6).unwrap();
    let m6_bytes = prov_a.get(&m6_key).unwrap();
    let m6 = decode_manifest(&lib, Some(writer_a), &m6_key, &m6_bytes).unwrap();
    let mut active_gen6_meta_keys: BTreeSet<String> = BTreeSet::new();
    let mut active_gen6_meta_bytes = m6_bytes.len() as u64;
    active_gen6_meta_keys.insert(m6_key.as_str());
    for (_, _, cref) in m6.chunks.all_refs() {
        if active_gen6_meta_keys.insert(cref.object_key.as_str()) {
            active_gen6_meta_bytes += cref.byte_length;
        }
    }
    assert_eq!(
        active_gen6_meta_bytes, gen6_b.get_bytes,
        "latest active Gen 6 manifest + referenced chunks must equal B's full metadata GET"
    );
    let superseded_gen6_meta_objs = after_gen6.metadata_count() - active_gen6_meta_keys.len();
    let superseded_gen6_meta_bytes = after_gen6.metadata_bytes() - active_gen6_meta_bytes;
    let net_growth_vs_gen1_bytes = after_gen6.total_bytes() - after_gen1.total_bytes();
    assert!(superseded_gen6_meta_bytes > 0);

    // Verify authoritative 3-gen pruning keeps latest 3 confirmed generations (4, 5, 6),
    // reclaims obsolete manifests & unreachable chunks, and leaves a clean library for a 3rd device C.
    backend_a.set_authoritative_for_pruning(true);
    let prune_outcome = prune_local_writer_history(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    let (pruned_manifests, pruned_chunks) = match prune_outcome {
        PruneOutcome::Pruned {
            deleted_manifests,
            deleted_chunks,
            ..
        } => (deleted_manifests.len(), deleted_chunks.len()),
        other => panic!("expected authoritative prune to reclaim gens 1..=3, got {other:?}"),
    };
    assert_eq!(pruned_manifests, 3);
    assert!(pruned_chunks >= 2);
    let after_prune = scan_bench_storage(&lib_root);
    let reclaimed_bytes = after_gen6.total_bytes() - after_prune.total_bytes();
    assert_eq!(after_prune.manifests_count, 3);
    assert_eq!(after_prune.blobs_count, 718);
    assert_eq!(
        after_prune.total_bytes() + reclaimed_bytes,
        after_gen6.total_bytes()
    );

    // 3rd fresh device C joins cleanly after pruning -> 358 live books + 358 covers.
    let (core_c, _) = boot_test_core(&dir.path().join("mac-c"));
    let backend_c = shared.device_backend(Some(SimulatedAccountToken::new("acct-359", 3)));
    let (token_c, bound_c, root_c) =
        capture_and_bind(&core_c.db, &core_c.secrets, backend_c.as_ref(), lib.clone());
    let mut prov_c = build_provider(
        Arc::clone(&backend_c),
        root_c,
        lib.clone(),
        bound_c,
        dir.path().join("stage-c"),
    );
    let rep_c = reconcile(
        &core_c.db,
        &token_c,
        PublicationRuntimeMode::Production,
        &mut prov_c,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rep_c.verified_complete);
    assert_eq!(rep_c.downloads.installed_books, 358);
    assert_eq!(rep_c.downloads.installed_covers, 358);
    assert!(books::get_book(&core_c, "book-358".to_string()).is_err());

    eprintln!(
        "\n=== #370 M4b/M6 359-Synthetic-Book IcloudProvider (provider_managed / Production) Benchmark ==="
    );
    eprintln!(
        "Synthetic payload note: 359 synthetic books (512+ B EPUB/PDF padding + synthetic PNG-header cover stubs) on library {}",
        lib.as_str()
    );
    eprintln!(
        "Gen 1 Initial 359 books : A PUTs={} ({} B), B GETs={} ({} B)",
        init_a.put_requests, init_a.put_bytes, init_b.get_requests, init_b.get_bytes
    );
    eprintln!(
        "Gen 2 10-turn coalesced : A PUTs={} ({} B), B GETs={} ({} B), final_progress={b_burst_prog}",
        burst_puts.len(),
        burst_put_bytes,
        burst_b.get_requests,
        burst_b.get_bytes
    );
    eprintln!(
        "Gen 3 Isolated turn #1  : A PUTs={} ({} B) [{}], B GETs={} ({} B)",
        turn_a.put_requests,
        turn_a.put_bytes,
        turn_breakdown.join(", "),
        turn_b.get_requests,
        turn_b.get_bytes
    );
    eprintln!(
        "Gen 4 One highlight note: A PUTs={} ({} B) [{}], B GETs={} ({} B)",
        note_a.put_requests,
        note_a.put_bytes,
        note_breakdown.join(", "),
        note_b.get_requests,
        note_b.get_bytes
    );
    eprintln!(
        "3x Repeated idle        : A PUTs={} ({} B) GETs={} ({} B) [local list hash reads={} ({} B)], B PUTs={} ({} B) GETs={} ({} B) [local list hash reads={} ({} B)]",
        idle_a.put_requests,
        idle_a.put_bytes,
        idle_a.get_requests,
        idle_a.get_bytes,
        idle_list_reads_a,
        idle_list_bytes_a,
        idle_b.put_requests,
        idle_b.put_bytes,
        idle_b.get_requests,
        idle_b.get_bytes,
        idle_list_reads_b,
        idle_list_bytes_b
    );
    eprintln!(
        "Gen 5 Isolated turn #2  : A PUTs={} ({} B), B GETs={} ({} B)",
        gen5_a.put_requests, gen5_a.put_bytes, gen5_b.get_requests, gen5_b.get_bytes
    );
    eprintln!(
        "Gen 6 Delete 1 bk+note  : A PUTs={} ({} B), B GETs={} ({} B; full metadata receive, 0 blobs)",
        gen6_a.put_requests, gen6_a.put_bytes, gen6_b.get_requests, gen6_b.get_bytes
    );
    eprintln!(
        "Retained after Gen 1    : total={} objs ({} B) | blobs={} ({} B) | metadata={} ({} B)",
        after_gen1.total_count(),
        after_gen1.total_bytes(),
        after_gen1.blobs_count,
        after_gen1.blobs_bytes,
        after_gen1.metadata_count(),
        after_gen1.metadata_bytes(),
    );
    eprintln!(
        "Retained after Gen 6 (macOS authoritative_for_pruning=false, 6 gens kept): total={} objs ({} B; net growth vs Gen 1 = +{} B) | blobs={} ({} B, incl. deleted book) | latest active metadata={} objs ({} B) | superseded metadata={} objs ({} B) | breakdown: manifests={} ({} B), catalog={} ({} B), reading_state={} ({} B), annotations={} ({} B), chats={} ({} B)",
        after_gen6.total_count(),
        after_gen6.total_bytes(),
        net_growth_vs_gen1_bytes,
        after_gen6.blobs_count,
        after_gen6.blobs_bytes,
        active_gen6_meta_keys.len(),
        active_gen6_meta_bytes,
        superseded_gen6_meta_objs,
        superseded_gen6_meta_bytes,
        after_gen6.manifests_count,
        after_gen6.manifests_bytes,
        after_gen6.catalog_count,
        after_gen6.catalog_bytes,
        after_gen6.reading_state_count,
        after_gen6.reading_state_bytes,
        after_gen6.annotations_count,
        after_gen6.annotations_bytes,
        after_gen6.chats_count,
        after_gen6.chats_bytes,
    );
    eprintln!(
        "Retained after authoritative 3-gen prune (pruned {} manifests + {} chunks, reclaimed {} B): total={} objs ({} B) | blobs={} ({} B) | manifests={} ({} B) | metadata={} ({} B) | 3rd device C joined 358 books cleanly",
        pruned_manifests,
        pruned_chunks,
        reclaimed_bytes,
        after_prune.total_count(),
        after_prune.total_bytes(),
        after_prune.blobs_count,
        after_prune.blobs_bytes,
        after_prune.manifests_count,
        after_prune.manifests_bytes,
        after_prune.metadata_count(),
        after_prune.metadata_bytes(),
    );

    // Confirm placeholder-path helper sanity check.
    let sample_p = PathBuf::from("/tmp/v2/0001.json");
    assert_eq!(
        icloud_placeholder_path(&sample_p),
        Some(PathBuf::from("/tmp/v2/.0001.json.icloud"))
    );
    let _ = (SYNC_STATUS_CHANGED_EVENT, BTreeSet::<String>::new());

    core_a.shutdown();
    core_b.shutdown();
    core_c.shutdown();
}

// =============================================================================
// 11. Security, Teardown, Mode-Isolation, Swift-Fixture & MCP-Guard Regressions
// =============================================================================

#[test]
fn boot_test_core_leaves_sentinel_packaged_mcp_configs_unchanged() {
    let dir = TempDir::new().unwrap();
    let sentinel_claude_orig = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": { "command": "other-mcp", "args": [] },
    "quill": {
      "command": "/Applications/Quill.app/Contents/MacOS/quill",
      "args": ["mcp"]
    }
  }
}
"#;
    let sentinel_codex_orig = concat!(
        "model = \"gpt-5\"\n\n",
        "[mcp_servers.other]\ncommand = \"other-mcp\"\nargs = []\n\n",
        "[mcp_servers.quill]\n",
        "command = \"/Applications/Quill.app/Contents/MacOS/quill\"\n",
        "args = [\"mcp\"]\n"
    );

    let fake_home_dev = dir.path().join("fake-home-dev");
    fs::create_dir_all(fake_home_dev.join(".codex")).unwrap();
    let claude_dev = fake_home_dev.join(".claude.json");
    let codex_dev = fake_home_dev.join(".codex").join("config.toml");
    fs::write(&claude_dev, sentinel_claude_orig).unwrap();
    fs::write(&codex_dev, sentinel_codex_orig).unwrap();

    // 1. Route the ACTUAL `host::boot` code path with `is_dev: true` through
    //    the disposable sentinel Claude/Codex config paths -> MUST leave both
    //    files byte-for-byte unchanged!
    let dev_boot_dir = dir.path().join("boot-dev");
    let dev_host = Arc::new(RecordingHost::default());
    let dev_core = crate::host::boot_with_mcp_config_paths(
        BootConfig {
            app_data_base_dir: dev_boot_dir.join("appdata"),
            log_dir: dev_boot_dir.join("logs"),
            dict_path: None,
            mcp_binary_path: dev_boot_dir.join("quill-mcp"),
            pdfium_path: None,
            is_dev: true,
            expected_identity: None,
        },
        dev_host,
        Some(&claude_dev),
        Some(&codex_dev),
    )
    .unwrap();
    assert!(dev_core.is_dev);
    assert_eq!(
        fs::read_to_string(&claude_dev).unwrap(),
        sentinel_claude_orig,
        "dev host::boot must leave Claude MCP config byte-for-byte unchanged"
    );
    assert_eq!(
        fs::read_to_string(&codex_dev).unwrap(),
        sentinel_codex_orig,
        "dev host::boot must leave Codex MCP config byte-for-byte unchanged"
    );
    dev_core.shutdown();

    // Also verify `boot_test_core` strictly uses `is_dev = true`.
    let (helper_core, _host) = boot_test_core(&dir.path().join("boot-helper"));
    assert!(
        helper_core.is_dev,
        "boot_test_core must strictly set is_dev = true"
    );
    helper_core.shutdown();

    // 2. Non-vacuity control on a SEPARATE disposable temp home: invoke the
    //    shared MCP repair helper directly with `is_dev = false` (never calling
    //    `host::boot` with `is_dev = false` in tests!) and parse JSON + TOML
    //    (Windows backslash safe!) to prove packaged mode WOULD rewrite both
    //    entries when `is_dev` is `false`.
    let fake_home_pkg = dir.path().join("fake-home-pkg");
    fs::create_dir_all(fake_home_pkg.join(".codex")).unwrap();
    let claude_pkg = fake_home_pkg.join(".claude.json");
    let codex_pkg = fake_home_pkg.join(".codex").join("config.toml");
    fs::write(&claude_pkg, sentinel_claude_orig).unwrap();
    fs::write(&codex_pkg, sentinel_codex_orig).unwrap();

    let pkg_boot_dir = dir.path().join("boot-pkg");
    let replacement_bin = pkg_boot_dir
        .join("fake-packaged-quill-mcp")
        .to_string_lossy()
        .into_owned();
    crate::commands::mcp::repair_legacy_mcp_configs_with_paths(
        false,
        &replacement_bin,
        Some(&claude_pkg),
        Some(&codex_pkg),
    );

    #[cfg(not(feature = "macos-sync-test-app"))]
    {
        let claude_val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&claude_pkg).unwrap()).unwrap();
        assert_eq!(
            claude_val["mcpServers"]["quill"]["command"].as_str(),
            Some(replacement_bin.as_str())
        );
        let codex_doc: toml_edit::DocumentMut =
            fs::read_to_string(&codex_pkg).unwrap().parse().unwrap();
        assert_eq!(
            codex_doc["mcp_servers"]["quill"]["command"].as_str(),
            Some(replacement_bin.as_str())
        );
    }
    #[cfg(feature = "macos-sync-test-app")]
    {
        assert_eq!(
            fs::read_to_string(&claude_pkg).unwrap(),
            sentinel_claude_orig,
            "sync-test build must never repair host Claude MCP config"
        );
        assert_eq!(
            fs::read_to_string(&codex_pkg).unwrap(),
            sentinel_codex_orig,
            "sync-test build must never repair host Codex MCP config"
        );
    }
}

#[test]
fn swift_ios_provider_managed_fixture_reconciles_through_icloud_provider() {
    let dir = TempDir::new().unwrap();
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/sync/format_fixtures/v2_provider_managed_ios");
    let case_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fixture_dir.join("case.json")).unwrap()).unwrap();
    let lib = lib_id(case_val["library_id"].as_str().unwrap());

    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let objects_dir = fixture_dir.join("objects");
    for obj in case_val["objects"].as_array().unwrap() {
        let rel_file = obj["file"].as_str().unwrap();
        let object_key_str = obj["object_key"].as_str().unwrap();
        let key = ObjectKey::parse(object_key_str).unwrap();
        let raw = fs::read(objects_dir.join(rel_file)).unwrap();
        let dst = shared
            .container_root()
            .join("Documents")
            .join(key.as_str());
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, &raw).unwrap();
        shared.confirm_upload(&key);
    }

    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-ios-interop", 1)));
    let (core, _host) = boot_test_core(&dir.path().join("desktop-reader"));
    let (token, bound, resolved) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());
    let mut prov = build_provider(
        Arc::clone(&backend),
        resolved,
        lib.clone(),
        bound,
        dir.path().join("stage-reader"),
    );

    let report = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(report.verified_complete);
    assert_eq!(report.downloads.installed_books, 2);
    assert_eq!(report.downloads.installed_covers, 1);

    // Verify mixed-case iOS UUID EPUB, PDF, cover, NFC/NFD description, and
    // PDF locator installed cleanly into the desktop SQLite library.
    let epub_bytes =
        fs::read(core.db.resolve_path("books/E621E1F8-C36C-495A-93FC-0C247A3E6E5F.epub")).unwrap();
    assert_eq!(
        Sha256Digest::from_bytes(&epub_bytes).as_prefixed_str(),
        "sha256:b84d2871496383ee8be5d412a7512156f971a57574d7aa9411bf608f1756437d"
    );
    let pdf_bytes = fs::read(core.db.resolve_path("books/book-pdf-managed-02.pdf")).unwrap();
    assert_eq!(
        Sha256Digest::from_bytes(&pdf_bytes).as_prefixed_str(),
        "sha256:d525013488f57d50829f6a0101c2060898a9b5329ce7a96158ba0a5f7c9b3b3a"
    );
    let (pdf_prog, pdf_cfi): (i64, Option<String>) = core
        .db
        .reader()
        .query_row(
            "SELECT progress, current_cfi FROM books WHERE id = 'book-pdf-managed-02'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pdf_prog, 100);
    assert_eq!(pdf_cfi.as_deref(), Some("pdf:v1:p12"));

    let cover_bytes: Vec<u8> = core
        .db
        .reader()
        .query_row(
            "SELECT cover_data FROM books WHERE id = 'E621E1F8-C36C-495A-93FC-0C247A3E6E5F'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        Sha256Digest::from_bytes(&cover_bytes).as_prefixed_str(),
        "sha256:7d0c8ed7272241b67377f311ef712e5439f97126a4d402370f5c8da178a4b981"
    );

    core.shutdown();
}

#[test]
fn mid_flight_sign_out_and_disconnect_abort_before_write_delete_or_commit() {
    use crate::sync::publish::pause_binding_for_account_change;
    use crate::sync::reconcile::{reconcile_with_hooks, InstallBoundary};

    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-abort-01");
    let backend_a = shared.device_backend(Some(SimulatedAccountToken::new("acct-abort", 1)));
    let (core_a, host_a) = boot_test_core(&dir.path().join("core-a"));
    let (token_a, bound_a, resolved_a) =
        capture_and_bind(&core_a.db, &core_a.secrets, backend_a.as_ref(), lib.clone());

    seed_book_with_files(
        &core_a.db,
        "book-abort-1",
        BookFormat::Epub,
        "Abort Book",
        "Author A",
        b"PK\x03\x04abort-book-bytes",
        None,
        10,
        Some("epubcfi(/6/2!/1)"),
    );

    // Part A: Barrier inside `coordinate_write` (put): sign out + fire account
    // notification mid-flight -> ZERO files written, ZERO receipts, ZERO host
    // completion dispatch!
    let entered_write = Arc::new(Mutex::new(None::<std::sync::mpsc::Sender<()>>));
    let (tx_w, rx_w) = std::sync::mpsc::channel();
    *entered_write.lock().unwrap() = Some(tx_w);
    let release_write = Arc::new(Barrier::new(2));
    let entered_w_hook = Arc::clone(&entered_write);
    let release_w_hook = Arc::clone(&release_write);
    backend_a.set_coord_write_hook(Some(Arc::new(move |_p| {
        if let Some(tx) = entered_w_hook.lock().unwrap().take() {
            let _ = tx.send(());
            release_w_hook.wait();
        }
        None
    })));

    let prov_a = build_provider(
        Arc::clone(&backend_a),
        resolved_a.clone(),
        lib.clone(),
        Arc::clone(&bound_a),
        dir.path().join("stage-a"),
    );
    core_a
        .sync_worker
        .attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a,
            default_fast_worker_config(),
        )
        .unwrap();

    host_a.clear();
    core_a.sync_worker.trigger_manual_sync();
    rx_w.recv_timeout(Duration::from_secs(3))
        .expect("worker must enter coordinate_write barrier");

    // Sign out while worker is blocked INSIDE coordinate_write!
    backend_a.set_account(None);
    backend_a.fire_account_change();
    assert_eq!(
        core_a.sync_worker.status().state,
        WorkerState::PausedAccountMismatch,
        "account sign-out must pause worker immediately without waiting for in-flight pass"
    );
    assert_eq!(
        load_destination(&core_a.db, &token_a.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::PausedAccountMismatch
    );
    release_write.wait();
    assert_eq!(
        core_a.sync_worker.shutdown(Duration::from_secs(2)),
        ShutdownOutcome::Clean
    );
    backend_a.set_coord_write_hook(None);

    // Zero objects were written into `Documents/v2/libraries/lib-abort-01`!
    let lib_dir = shared
        .container_root()
        .join("Documents")
        .join("v2")
        .join("libraries")
        .join(lib.as_str());
    let mut created_files = Vec::new();
    fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    collect_files(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
    }
    collect_files(&lib_dir, &mut created_files);
    assert!(
        created_files.is_empty(),
        "aborted mid-flight write must create zero files, found {created_files:?}"
    );
    assert!(load_reconcile_state(&core_a.db, &token_a.destination)
        .unwrap()
        .and_then(|s| s.last_verified_sync_at)
        .is_none());

    // Part B: Sign back in, publish 4 generations, then hit delete barrier
    // during pruning and disconnect mid-flight -> gen 1 manifest MUST survive!
    backend_a.set_account(Some(SimulatedAccountToken::new("acct-abort", 2)));
    let token_a2 = resume_icloud_if_same_account(
        &core_a.db,
        &core_a.secrets,
        backend_a.as_ref(),
        &token_a.destination,
    )
    .unwrap();
    let mut prov_direct = build_provider(
        Arc::clone(&backend_a),
        resolved_a.clone(),
        lib.clone(),
        Arc::clone(&bound_a),
        dir.path().join("stage-a2"),
    );
    backend_a.set_authoritative_for_pruning(false);
    let mut manifests = Vec::new();
    for g in 1..=4i32 {
        if g > 1 {
            books::do_update_reading_progress(
                "book-abort-1",
                10 + g * 15,
                Some(&format!("epubcfi(/6/2!/{g})")),
                &core_a.db,
            )
            .unwrap();
        }
        let r1 = reconcile(
            &core_a.db,
            &token_a2,
            PublicationRuntimeMode::Production,
            &mut prov_direct,
            ReconcileTrigger::Manual,
            &ReconcileOptions::default(),
        )
        .unwrap();
        if let PublishCycleOutcome::StagedPendingConfirmation { manifest_key, .. } = r1.publish {
            manifests.push(manifest_key);
        }
        shared.confirm_all_staged_uploads();
        let _ = reconcile(
            &core_a.db,
            &token_a2,
            PublicationRuntimeMode::Production,
            &mut prov_direct,
            ReconcileTrigger::Manual,
            &ReconcileOptions::default(),
        )
        .unwrap();
    }
    assert_eq!(manifests.len(), 4);
    let gen1_path = shared
        .container_root()
        .join("Documents")
        .join(manifests[0].as_str());
    assert!(gen1_path.exists());

    backend_a.set_authoritative_for_pruning(true);
    let (tx_d, rx_d) = std::sync::mpsc::channel();
    let entered_d = Arc::new(Mutex::new(Some(tx_d)));
    let release_d = Arc::new(Barrier::new(2));
    let entered_d_h = Arc::clone(&entered_d);
    let release_d_h = Arc::clone(&release_d);
    let target_del = gen1_path.clone();
    backend_a.set_coord_write_hook(Some(Arc::new(move |p| {
        if p == target_del {
            if let Some(tx) = entered_d_h.lock().unwrap().take() {
                let _ = tx.send(());
                release_d_h.wait();
            }
        }
        None
    })));

    let prov_a_del = build_provider(
        Arc::clone(&backend_a),
        resolved_a.clone(),
        lib.clone(),
        Arc::clone(&bound_a),
        dir.path().join("stage-a-del"),
    );
    core_a
        .sync_worker
        .attach(
            token_a2.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a_del,
            default_fast_worker_config(),
        )
        .unwrap();
    core_a.sync_worker.trigger_manual_sync();
    rx_d.recv_timeout(Duration::from_secs(3))
        .expect("worker must enter delete coordinate_write barrier");
    let worker_ref = Arc::clone(&core_a.sync_worker);
    let disc_thread = std::thread::spawn(move || worker_ref.disconnect(Duration::from_secs(3)));
    // Give `disconnect` a moment to invalidate cancel/abort/DB before releasing barrier.
    assert!(wait_until(Duration::from_secs(2), || {
        load_destination(&core_a.db, &token_a2.destination)
            .ok()
            .flatten()
            .is_some_and(|d| d.status == DestinationStatus::Disconnected)
    }));
    release_d.wait();
    assert_eq!(disc_thread.join().unwrap().unwrap(), ShutdownOutcome::Clean);
    backend_a.set_coord_write_hook(None);
    assert!(
        gen1_path.exists(),
        "aborted mid-flight delete MUST leave gen 1 manifest untouched on disk!"
    );

    // Part C: Abort-flag ALONE (with SQLite binding STILL ACTIVE, not paused!)
    // stops metadata commit, pre-install, post-rename DB commit (recovering via
    // existing crash recovery), AND restart staged confirmation commit!
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-abort", 9)));
    let (core_b, _host_b) = boot_test_core(&dir.path().join("core-b"));
    let (token_b, bound_b, resolved_b) =
        capture_and_bind(&core_b.db, &core_b.secrets, backend_b.as_ref(), lib.clone());
    let mut prov_b = build_provider(
        Arc::clone(&backend_b),
        resolved_b.clone(),
        lib.clone(),
        Arc::clone(&bound_b),
        dir.path().join("stage-b"),
    );

    // C1: Abort flag ALONE at `DuringMetadataReadBeforeCommit` (DB binding stays active!).
    let abort_meta = Arc::new(AtomicBool::new(false));
    let abort_meta_hook = Arc::clone(&abort_meta);
    let mut meta_hook =
        move |boundary: InstallBoundary, _item: Option<(&str, crate::sync::reconcile::AssetKind)>| {
            if boundary == InstallBoundary::DuringMetadataReadBeforeCommit {
                abort_meta_hook.store(true, Ordering::Release);
            }
            Ok(())
        };
    let opts_meta = ReconcileOptions {
        abort_flag: Some(Arc::clone(&abort_meta)),
        ..Default::default()
    };
    let err_meta = reconcile_with_hooks(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &opts_meta,
        Some(&mut meta_hook),
    )
    .unwrap_err();
    assert!(
        err_meta.to_string().contains("stale"),
        "pre-commit metadata abort alone must fail closed, got {err_meta:?}"
    );
    assert_eq!(
        books::query_books(&core_b.db, None, None, None, None, 50)
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        load_destination(&core_b.db, &token_b.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Active
    );

    // C2: Abort flag ALONE at `AfterVerifyBeforeInstall` (DB binding stays active!).
    let abort_inst = Arc::new(AtomicBool::new(false));
    let abort_inst_hook = Arc::clone(&abort_inst);
    let mut inst_hook =
        move |boundary: InstallBoundary, _item: Option<(&str, crate::sync::reconcile::AssetKind)>| {
            if boundary == InstallBoundary::AfterVerifyBeforeInstall {
                abort_inst_hook.store(true, Ordering::Release);
            }
            Ok(())
        };
    let opts_inst = ReconcileOptions {
        abort_flag: Some(Arc::clone(&abort_inst)),
        ..Default::default()
    };
    let err_inst = reconcile_with_hooks(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &opts_inst,
        Some(&mut inst_hook),
    )
    .unwrap_err();
    assert!(
        err_inst.to_string().contains("stale"),
        "pre-install abort alone must fail closed, got {err_inst:?}"
    );
    assert!(
        !core_b.db.resolve_path("books/book-abort-1.epub").exists(),
        "aborted install MUST NOT install book file into books/"
    );
    assert!(load_reconcile_state(&core_b.db, &token_b.destination)
        .unwrap()
        .and_then(|s| s.last_verified_sync_at)
        .is_none());

    // C3: Abort flag ALONE at `AfterFileRenameBeforeDbCommit` (DB binding stays
    //     active!) rolls back the SQLite queue deletion & leaves
    //     `last_verified_sync_at` untouched; next clean pass recovers via
    //     existing crash recovery!
    let abort_post_rename = Arc::new(AtomicBool::new(false));
    let abort_post_rename_hook = Arc::clone(&abort_post_rename);
    let mut rename_hook =
        move |boundary: InstallBoundary, _item: Option<(&str, crate::sync::reconcile::AssetKind)>| {
            if boundary == InstallBoundary::AfterFileRenameBeforeDbCommit {
                abort_post_rename_hook.store(true, Ordering::Release);
            }
            Ok(())
        };
    let opts_rename = ReconcileOptions {
        abort_flag: Some(Arc::clone(&abort_post_rename)),
        ..Default::default()
    };
    let err_rename = reconcile_with_hooks(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &opts_rename,
        Some(&mut rename_hook),
    )
    .unwrap_err();
    assert!(
        err_rename.to_string().contains("stale"),
        "post-rename abort alone must roll back DB commit, got {err_rename:?}"
    );
    let queue_remaining: i64 = core_b
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_download_queue", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        queue_remaining, 1,
        "rolled-back post-rename commit must preserve download queue row for crash recovery"
    );
    assert!(load_reconcile_state(&core_b.db, &token_b.destination)
        .unwrap()
        .and_then(|s| s.last_verified_sync_at)
        .is_none());

    // Clean recovery completes cleanly!
    let rec_recover = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(rec_recover.verified_complete);
    assert!(core_b.db.resolve_path("books/book-abort-1.epub").exists());

    // C4: Restart confirmation abort ALONE after final staged manifest
    //     `confirmation_status` verification and BEFORE taking DB write lock
    //     (while DB binding stays active!): must NOT clear dirty revisions or
    //     delete the staged generation!
    books::do_update_reading_progress(
        "book-abort-1",
        88,
        Some("epubcfi(/6/2!/restart-confirm-abort)"),
        &core_b.db,
    )
    .unwrap();
    let stage_rep = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    let PublishCycleOutcome::StagedPendingConfirmation { manifest_key, .. } = stage_rep.publish
    else {
        panic!("expected staged generation, got {:?}", stage_rep.publish);
    };
    shared.confirm_all_staged_uploads();

    struct AbortAfterManifestConfirmProvider {
        inner: IcloudProvider<InjectedIcloudBackend>,
        target_manifest: ObjectKey,
        abort_flag: Arc<AtomicBool>,
    }
    impl SyncObjectProvider for AbortAfterManifestConfirmProvider {
        fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
            self.inner.put_immutable(key, bytes)
        }
        fn put_immutable_file(
            &mut self,
            key: &ObjectKey,
            path: &Path,
            expected: &ObjectMeta,
        ) -> ProviderResult<PutOutcome> {
            self.inner.put_immutable_file(key, path, expected)
        }
        fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
            let res = self.inner.confirmation_status(key)?;
            if *key == self.target_manifest && matches!(res, ConfirmationStatus::Confirmed { .. }) {
                // Simulate shutdown/sign-out right after the LAST staged object
                // verified remotely, BEFORE taking the SQLite write lock!
                self.abort_flag.store(true, Ordering::Release);
            }
            Ok(res)
        }
        fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
            self.inner.head(key)
        }
        fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
            self.inner.get(key)
        }
        fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
            self.inner.get_to_file(key, dest)
        }
        fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
            self.inner.list_prefix(prefix)
        }
        fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
            self.inner.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
        ) -> ProviderResult<bool> {
            self.inner.verify_complete_writer_manifest_coverage(
                writer_prefix,
                visible_confirmed_manifests,
                accounted_staged_manifests,
            )
        }
        fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
            self.inner.has_unresolved_placeholders(library_prefix)
        }
        fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
            self.inner.unresolved_discovery_reason(library_prefix)
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            self.inner.discover_sibling_libraries()
        }
    }

    let abort_confirm = Arc::new(AtomicBool::new(false));
    let mut spy_confirm = AbortAfterManifestConfirmProvider {
        inner: prov_b,
        target_manifest: manifest_key,
        abort_flag: Arc::clone(&abort_confirm),
    };
    let opts_confirm = ReconcileOptions {
        abort_flag: Some(Arc::clone(&abort_confirm)),
        ..Default::default()
    };
    let err_confirm = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut spy_confirm,
        ReconcileTrigger::Launch,
        &opts_confirm,
    )
    .unwrap_err();
    assert!(
        err_confirm.to_string().contains("stale"),
        "restart confirmation abort alone must fail closed before DB commit, got {err_confirm:?}"
    );
    assert!(
        load_staged_generation_summary(&core_b.db, &token_b.destination)
            .unwrap()
            .is_some(),
        "aborted restart confirmation MUST NOT delete staged generation!"
    );
    let dirty_remaining: i64 = core_b
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
        .unwrap();
    assert!(
        dirty_remaining >= 1,
        "aborted restart confirmation MUST NOT clear dirty revisions!"
    );
    // Keep `pause_binding_for_account_change` referenced cleanly.
    let _ = pause_binding_for_account_change;

    core_a.shutdown();
    core_b.shutdown();
}

#[test]
fn coordinator_redirects_file_swap_and_atomic_exclusive_placement() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib_a = lib_id("lib-redir-a");
    let lib_b = lib_id("lib-redir-b");
    let tok = SimulatedAccountToken::new("acct-redir", 1);
    let backend = shared.device_backend(Some(tok.clone()));
    let mut prov = build_provider(
        Arc::clone(&backend),
        resolve_for_test(backend.as_ref()),
        lib_a.clone(),
        Arc::new(tok),
        dir.path().join("stage"),
    );

    let docs = shared.container_root().join("Documents");
    let legacy_file = docs.join("legacy-precious.db");
    fs::create_dir_all(&docs).unwrap();
    fs::write(&legacy_file, b"legacy-precious-bytes").unwrap();

    let writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let key_a = ObjectKey::manifest(lib_a.clone(), writer, 1).unwrap();
    let key_sibling = ObjectKey::manifest(lib_b.clone(), writer, 1).unwrap();
    let sibling_file = docs.join(key_sibling.as_str());
    fs::create_dir_all(sibling_file.parent().unwrap()).unwrap();
    fs::write(&sibling_file, b"sibling-bytes").unwrap();

    // 1. Redirecting `coordinate_write` to legacy Documents/ or sibling library is REJECTED!
    let legacy_clone = legacy_file.clone();
    backend.set_coord_write_hook(Some(Arc::new(move |_| Some(legacy_clone.clone()))));
    assert!(matches!(
        prov.put_immutable(&key_a, br#"{"ok":1}"#),
        Err(ProviderError::LocalSource { ref detail, .. }) if detail == "path_aliasing_rejected"
    ));
    assert_eq!(fs::read(&legacy_file).unwrap(), b"legacy-precious-bytes");

    let sibling_clone = sibling_file.clone();
    backend.set_coord_write_hook(Some(Arc::new(move |_| Some(sibling_clone.clone()))));
    assert!(matches!(
        prov.put_immutable(&key_a, br#"{"ok":1}"#),
        Err(ProviderError::LocalSource { ref detail, .. }) if detail == "path_aliasing_rejected"
    ));
    assert_eq!(fs::read(&sibling_file).unwrap(), b"sibling-bytes");
    backend.set_coord_write_hook(None);

    // Clear the sibling directory before legitimate writes (mutation boundary
    // blocks writes while a second v2 library directory is visible).
    let sibling_lib_dir = docs.join("v2").join("libraries").join(lib_b.as_str());
    fs::remove_dir_all(&sibling_lib_dir).unwrap();

    // Stage and confirm legitimately, then test read and delete redirects.
    assert!(matches!(
        prov.put_immutable(&key_a, br#"{"ok":1}"#).unwrap(),
        PutOutcome::Staged { .. }
    ));
    shared.confirm_upload(&key_a);

    fs::create_dir_all(sibling_file.parent().unwrap()).unwrap();
    fs::write(&sibling_file, b"sibling-bytes").unwrap();
    let sibling_clone2 = sibling_file.clone();
    backend.set_coord_read_hook(Some(Arc::new(move |_| Some(sibling_clone2.clone()))));
    assert!(matches!(
        prov.get(&key_a),
        Err(ProviderError::LocalSource { ref detail, .. }) if detail == "path_aliasing_rejected"
    ));
    assert!(matches!(
        prov.head(&key_a),
        Err(ProviderError::LocalSource { ref detail, .. }) if detail == "path_aliasing_rejected"
    ));
    backend.set_coord_read_hook(None);
    fs::remove_dir_all(&sibling_lib_dir).unwrap();

    let legacy_clone2 = legacy_file.clone();
    backend.set_coord_write_hook(Some(Arc::new(move |_| Some(legacy_clone2.clone()))));
    assert!(matches!(
        prov.delete(&key_a),
        Err(ProviderError::LocalSource { ref detail, .. }) if detail == "path_aliasing_rejected"
    ));
    assert!(legacy_file.exists(), "redirected delete must NEVER touch legacy file");
    backend.set_coord_write_hook(None);

    // 2. Mid-coordination swap race: target file replaced with different bytes
    //    (new inode / identity) inside `coordinate_read` -> rejected cleanly!
    let target_a = docs.join(key_a.as_str());
    let target_swap = target_a.clone();
    backend.set_coord_read_hook(Some(Arc::new(move |_| {
        let replacement = target_swap.with_extension("swap");
        fs::write(&replacement, b"{\"swapped\":999}").unwrap();
        fs::rename(&replacement, &target_swap).unwrap();
        None
    })));
    let swap_err = prov.get(&key_a).unwrap_err();
    assert!(
        swap_err.to_string().contains("file_identity_changed_mid_read")
            || swap_err.to_string().contains("state_changed"),
        "mid-read swap must be rejected cleanly, got {swap_err:?}"
    );
    backend.set_coord_read_hook(None);

    // 2b. Mid-coordination symlink swap race (Unix): target replaced by symlink
    //     between `item_state` and `open_regular_file_nofollow` -> `symlink_rejected`!
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let key_sym = ObjectKey::manifest(lib_a.clone(), writer, 2).unwrap();
        prov.put_immutable(&key_sym, br#"{"sym":2}"#).unwrap();
        shared.confirm_upload(&key_sym);
        let target_sym = docs.join(key_sym.as_str());
        let outside = dir.path().join("outside-secret");
        fs::write(&outside, b"secret-bytes").unwrap();
        let target_sym_c = target_sym.clone();
        let outside_c = outside.clone();
        backend.set_coord_read_hook(Some(Arc::new(move |_| {
            let _ = fs::remove_file(&target_sym_c);
            let _ = symlink(&outside_c, &target_sym_c);
            None
        })));
        assert!(matches!(
            prov.get(&key_sym),
            Err(ProviderError::LocalSource { ref detail, .. }) if detail == "symlink_rejected"
        ));
        backend.set_coord_read_hook(None);
    }

    // 3. Atomic exclusive placement:
    //    (a) macOS `PermissionDenied` on hard_link exercises `renamex_np(RENAME_EXCL)`
    //        and preserves existing bytes without overwriting on race.
    //    (b) Unsupported hard_link error fails closed with zero partial file created!
    #[cfg(target_os = "macos")]
    {
        let key_excl = ObjectKey::manifest(lib_a.clone(), writer, 3).unwrap();
        prov.set_force_hard_link_error(Some(std::io::ErrorKind::PermissionDenied));
        assert!(matches!(
            prov.put_immutable(&key_excl, br#"{"renamex":true}"#).unwrap(),
            PutOutcome::Staged { .. }
        ));
        // Conflicting bytes at the same key MUST return OccupiedKeyConflict
        // without ever overwriting or unlinking the existing object.
        assert!(matches!(
            prov.put_immutable(&key_excl, br#"{"renamex":false}"#),
            Err(ProviderError::OccupiedKeyConflict { .. })
        ));
        assert_eq!(
            fs::read(docs.join(key_excl.as_str())).unwrap(),
            br#"{"renamex":true}"#
        );
    }

    let key_fail = ObjectKey::manifest(lib_a.clone(), writer, 4).unwrap();
    prov.set_force_hard_link_error(Some(std::io::ErrorKind::Unsupported));
    let fail_err = prov.put_immutable(&key_fail, br#"{"fail":4}"#).unwrap_err();
    assert!(
        fail_err
            .to_string()
            .contains("atomic_exclusive_placement_failed"),
        "expected fail-closed atomic_exclusive_placement_failed, got {fail_err:?}"
    );
    assert!(
        !docs.join(key_fail.as_str()).exists(),
        "failed exclusive placement MUST leave zero partial file at target path"
    );
    prov.set_force_hard_link_error(None);
}

#[test]
fn stale_downloaded_copies_and_mid_verification_state_flips_are_unresolved() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-stale-dl");
    let tok = SimulatedAccountToken::new("acct-stale-dl", 1);
    let backend = shared.device_backend(Some(tok.clone()));
    let mut prov = build_provider(
        Arc::clone(&backend),
        resolve_for_test(backend.as_ref()),
        lib.clone(),
        Arc::new(tok),
        dir.path().join("stage"),
    );

    let key = ObjectKey::blob(lib.clone(), Sha256Digest::from_bytes(b"current-blob-bytes"));
    assert!(matches!(
        prov.put_immutable(&key, b"current-blob-bytes").unwrap(),
        PutOutcome::Staged { .. }
    ));

    // 1. Stale `DownloadAvailability::Downloaded` EVEN when `is_uploaded == false`:
    //    must be treated as unresolved, trigger `start_downloading`, and NEVER
    //    return stale bytes or claim Confirmed/Staged!
    backend.mark_stale_downloaded(&key);
    backend.clear_download_requests();
    assert!(prov.head(&key).unwrap().is_none());
    assert!(matches!(prov.get(&key), Err(ProviderError::Transient { .. })));
    assert!(matches!(
        prov.confirmation_status(&key),
        Err(ProviderError::Transient { .. })
    ));
    assert!(
        !backend.download_requests().is_empty(),
        "stale Downloaded copy must request download even when !is_uploaded"
    );
    assert!(prov.has_unresolved_placeholders(&ObjectKey::library_prefix(&lib)));

    // Same when `is_uploaded == true` until materialized to `Current`:
    shared.confirm_upload(&key);
    assert!(prov.head(&key).unwrap().is_none());
    assert!(matches!(prov.get(&key), Err(ProviderError::Transient { .. })));
    let list_while_stale = prov.list_prefix(&ObjectKey::library_prefix(&lib)).unwrap();
    assert!(list_while_stale.is_empty());

    // Materialize to `Current` -> now readable & confirmed!
    backend.materialize_download(&key);
    assert!(matches!(
        prov.confirmation_status(&key).unwrap(),
        ConfirmationStatus::Confirmed { .. }
    ));
    assert_eq!(prov.get(&key).unwrap(), b"current-blob-bytes");

    // 2. Mid-verification upload-state flip: `is_uploaded` flips to `false`
    //    inside `coordinate_read` -> MUST refuse `Confirmed` and delete `dest`
    //    on `get_to_file`!
    let backend_flip = Arc::clone(&backend);
    let key_flip = key.clone();
    backend.set_coord_read_hook(Some(Arc::new(move |_| {
        backend_flip.unconfirm_upload(&key_flip);
        None
    })));
    assert!(
        matches!(
            prov.confirmation_status(&key).unwrap(),
            ConfirmationStatus::Staged { .. }
        ),
        "mid-read unconfirm must NOT return Confirmed"
    );
    shared.confirm_upload(&key);
    let dest = dir.path().join("aborted-dest.bin");
    assert!(matches!(
        prov.get_to_file(&key, &dest),
        Err(ProviderError::Transient { ref reason, .. }) if reason == "state_changed_mid_read"
    ));
    assert!(!dest.exists(), "get_to_file must unlink dest on post-read state flip");
    backend.set_coord_read_hook(None);

    // 3. `is_uploading == true` or `downloading_error` blocks Confirmed / readable!
    shared.confirm_upload(&key);
    shared.set_uploading(&key, true);
    assert!(matches!(
        prov.confirmation_status(&key).unwrap(),
        ConfirmationStatus::Staged { .. }
    ));
    assert!(prov.head(&key).unwrap().is_none());
    shared.set_uploading(&key, false);

    backend.set_download_error(&key, IcloudTransferErrorKind::Offline, "offline_dl");
    assert!(matches!(
        prov.confirmation_status(&key),
        Err(ProviderError::Transient { .. })
    ));
    assert!(matches!(prov.head(&key), Err(ProviderError::Transient { .. })));
    backend.clear_download_error(&key);
}

#[test]
fn activation_boundaries_and_paused_account_switch_cannot_be_bypassed() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib_a = lib_id("lib-act-a");
    let lib_b = lib_id("lib-act-b");
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-a", 1)));
    let (core, _host) = boot_test_core(&dir.path().join("core"));
    let (token_a, bound_a, resolved_a) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib_a.clone());

    // 1. `SyncWorker::attach` refuses `OfflineSimulator`, read-only consent,
    //    and mismatched `library_id`.
    let prov_ok = build_provider(
        Arc::clone(&backend),
        resolved_a.clone(),
        lib_a.clone(),
        Arc::clone(&bound_a),
        dir.path().join("st1"),
    );
    assert_eq!(
        core.sync_worker.attach(
            token_a.clone(),
            PublicationRuntimeMode::OfflineSimulator,
            &consent_ok(),
            prov_ok,
            default_fast_worker_config(),
        ),
        Err(IcloudError::ConsentRequired)
    );

    let prov_ro = build_provider(
        Arc::clone(&backend),
        resolved_a.clone(),
        lib_a.clone(),
        Arc::clone(&bound_a),
        dir.path().join("st2"),
    );
    assert_eq!(
        core.sync_worker.attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &IcloudConsent::read_only_discovery(),
            prov_ro,
            default_fast_worker_config(),
        ),
        Err(IcloudError::DisclosureNotAcknowledged)
    );

    let prov_wrong_lib = build_provider(
        Arc::clone(&backend),
        resolved_a.clone(),
        lib_b.clone(),
        Arc::clone(&bound_a),
        dir.path().join("st3"),
    );
    assert_eq!(
        core.sync_worker.attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_wrong_lib,
            default_fast_worker_config(),
        ),
        Err(IcloudError::PathAliasingRejected)
    );

    // 2. Account A has ZERO pending staged generations, then switches to
    //    Account B and pauses as `paused_account_mismatch`. Ordinary
    //    `bind_icloud_destination` MUST fail with `AccountSwitchConfirmationRequired`!
    backend.set_account(Some(SimulatedAccountToken::new("apple-private-token-b", 1)));
    assert_eq!(
        verify_or_pause_bound_account(&core.db, &core.secrets, backend.as_ref(), &token_a.destination)
            .unwrap(),
        AccountVerification::MismatchedAccount
    );
    assert!(
        load_staged_generation_summary(&core.db, &token_a.destination)
            .unwrap()
            .is_none(),
        "precondition: zero staged generations exist on paused Account A"
    );

    let bypass_res = bind_icloud_destination(
        &core.db,
        &core.secrets,
        backend.as_ref(),
        false,
        &consent_ok(),
        lib_b.clone(),
    );
    assert_eq!(
        bypass_res.err(),
        Some(IcloudError::AccountSwitchConfirmationRequired),
        "ordinary bind MUST NOT bypass confirm_icloud_account_switch when an iCloud row is paused_account_mismatch"
    );

    // 3. `ResolvedIcloudContainer` Debug redacts private container root!
    let container_str = shared.container_root().to_string_lossy().to_string();
    assert!(
        !format!("{resolved_a:?}").contains(&container_str),
        "ResolvedIcloudContainer Debug must redact root path"
    );

    // 4. AccountSwitchConfirmation pins BOTH intended new account AND intended
    //    library ID: confirmation for A->B on lib_b MUST fail if reused for
    //    another library OR after switching to account C!
    let live_b = backend.current_account_token().unwrap().unwrap();
    let confirmation = AccountSwitchConfirmation::new(
        token_a.destination.account_id.clone(),
        Arc::clone(&live_b),
        lib_b.clone(),
        PROVIDER_MANAGED_DISCLOSURE_ID,
    )
    .unwrap();
    let confirmation_dbg = format!("{confirmation:?}");
    assert!(confirmation_dbg.contains("<redacted>"));
    assert!(!confirmation_dbg.contains("apple-private-token-b"));

    // Wrong target library rejected!
    assert_eq!(
        confirm_icloud_account_switch(
            &core.db,
            &core.secrets,
            backend.as_ref(),
            false,
            &consent_ok(),
            &confirmation,
            &token_a.destination,
            lib_id("lib-act-c"),
        )
        .err(),
        Some(IcloudError::AccountSwitchConfirmationRequired)
    );

    // Switching live account to C invalidates the A->B confirmation fail-closed!
    backend.set_account(Some(SimulatedAccountToken::new("acct-c", 1)));
    assert_eq!(
        confirm_icloud_account_switch(
            &core.db,
            &core.secrets,
            backend.as_ref(),
            false,
            &consent_ok(),
            &confirmation,
            &token_a.destination,
            lib_b.clone(),
        )
        .err(),
        Some(IcloudError::AccountSwitchConfirmationRequired),
        "confirmation for A->B must NEVER bind account C!"
    );

    // Restoring intended account B succeeds and transitions old paused row to disconnected.
    backend.set_account(Some(SimulatedAccountToken::new("apple-private-token-b", 2)));
    let (token_b, _bound_b, _resolved_b) = confirm_icloud_account_switch(
        &core.db,
        &core.secrets,
        backend.as_ref(),
        false,
        &consent_ok(),
        &confirmation,
        &token_a.destination,
        lib_b,
    )
    .unwrap();
    assert_ne!(
        token_b.destination.account_id,
        token_a.destination.account_id
    );
    assert_eq!(
        load_destination(&core.db, &token_a.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Disconnected
    );

    core.shutdown();
}

#[test]
fn bounded_observer_teardown_refuses_overlapping_reattach_and_clears_stale_status() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-obs-stop");
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-obs", 1)));
    let (core, _host) = boot_test_core(&dir.path().join("core"));
    let (token, bound, resolved) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());

    // 1. Concurrent `attach` attempted WHILE `shutdown` is STILL actively
    //    blocked inside observer stop (BEFORE `shutdown` returns!) MUST be
    //    refused immediately with `previous_worker_still_stopping` so old
    //    teardown can NEVER overlap a new session or clobber its status!
    let (tx_in_stop, rx_in_stop) = std::sync::mpsc::channel();
    let tx_in_stop_slot = Arc::new(Mutex::new(Some(tx_in_stop)));
    let obs_barrier_active = Arc::new(Barrier::new(2));
    let obs_barrier_active_hook = Arc::clone(&obs_barrier_active);
    let tx_in_stop_hook = Arc::clone(&tx_in_stop_slot);
    backend.set_observer_stop_hook(Some(Arc::new(move |_timeout| {
        if let Some(tx) = tx_in_stop_hook.lock().unwrap().take() {
            let _ = tx.send(());
        }
        obs_barrier_active_hook.wait();
        true
    })));
    let prov0 = build_provider(
        Arc::clone(&backend),
        resolved.clone(),
        lib.clone(),
        Arc::clone(&bound),
        dir.path().join("stage-0"),
    );
    core.sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov0,
            default_fast_worker_config(),
        )
        .unwrap();

    let worker_shut = Arc::clone(&core.sync_worker);
    let shut_thread = std::thread::spawn(move || worker_shut.shutdown(Duration::from_secs(2)));
    rx_in_stop
        .recv_timeout(Duration::from_secs(2))
        .expect("shutdown must enter observer stop_bounded");

    // While `shut_thread` is STILL blocked inside observer stop, `attach` MUST
    // fail with `previous_worker_still_stopping`!
    let prov_overlap = build_provider(
        Arc::clone(&backend),
        resolved.clone(),
        lib.clone(),
        Arc::clone(&bound),
        dir.path().join("stage-overlap"),
    );
    let overlap_err = core
        .sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_overlap,
            default_fast_worker_config(),
        )
        .unwrap_err();
    assert!(
        matches!(overlap_err, IcloudError::Io { ref code } if code == "previous_worker_still_stopping"),
        "attach during active shutdown teardown must fail with previous_worker_still_stopping, got {overlap_err:?}"
    );
    obs_barrier_active.wait();
    assert_eq!(shut_thread.join().unwrap(), ShutdownOutcome::Clean);
    assert_eq!(core.sync_worker.status().state, WorkerState::Disabled);

    // 2. Attach and complete one verified pass so `last_report` and
    //    `verified_complete` are populated, then test timed-out shutdown.
    let obs_barrier = Arc::new(Barrier::new(2));
    let obs_barrier_hook = Arc::clone(&obs_barrier);
    backend.set_observer_stop_hook(Some(Arc::new(move |_timeout| {
        obs_barrier_hook.wait();
        true
    })));
    let prov1 = build_provider(
        Arc::clone(&backend),
        resolved.clone(),
        lib.clone(),
        Arc::clone(&bound),
        dir.path().join("stage-1"),
    );
    core.sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov1,
            default_fast_worker_config(),
        )
        .unwrap();
    let FlushOutcome::Completed(st1) = core.sync_worker.flush_now(Duration::from_secs(3), false)
    else {
        panic!("expected completed flush");
    };
    assert!(st1.verified_complete);
    assert!(core.sync_worker.last_report().is_some());

    // Shutdown with 120ms timeout while observer `stop_bounded` is blocked on
    // `obs_barrier` -> MUST return `TimedOut` within bound!
    let t0 = Instant::now();
    let out = core.sync_worker.shutdown(Duration::from_millis(120));
    let elapsed = t0.elapsed();
    assert_eq!(out, ShutdownOutcome::TimedOut);
    assert!(
        elapsed < Duration::from_millis(700),
        "blocked observer teardown must remain strictly bounded, took {elapsed:?}"
    );

    // Immediate reattach while previous observer stop is still lingering MUST
    // be refused with `previous_worker_still_stopping`!
    backend.set_observer_stop_hook(None);
    let prov2 = build_provider(
        Arc::clone(&backend),
        resolved.clone(),
        lib.clone(),
        Arc::clone(&bound),
        dir.path().join("stage-2"),
    );
    let reattach_err = core
        .sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov2,
            default_fast_worker_config(),
        )
        .unwrap_err();
    assert!(
        matches!(reattach_err, IcloudError::Io { ref code } if code == "previous_worker_still_stopping"),
        "expected previous_worker_still_stopping, got {reattach_err:?}"
    );

    // Release observer barrier, wait for cleanup, then reattach succeeds and
    // clears stale `last_report` and `verified_complete`!
    obs_barrier.wait();
    assert!(wait_until(Duration::from_secs(2), || {
        let p = build_provider(
            Arc::clone(&backend),
            resolved.clone(),
            lib.clone(),
            Arc::clone(&bound),
            dir.path().join("stage-3"),
        );
        core.sync_worker
            .attach(
                token.clone(),
                PublicationRuntimeMode::Production,
                &consent_ok(),
                p,
                default_fast_worker_config(),
            )
            .is_ok()
    }));
    let fresh_st = core.sync_worker.status();
    assert!(!fresh_st.verified_complete);
    assert_eq!(fresh_st.completed_passes, 0);
    assert!(fresh_st.last_verified_sync_at.is_none());
    assert!(core.sync_worker.last_report().is_none());

    core.shutdown();
}

#[test]
fn quota_error_status_manual_retry_backoff_bypass_and_account_check_flush_ordering() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-status-01");
    let backend_a = shared.device_backend(Some(SimulatedAccountToken::new("acct-st", 1)));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-st", 2)));
    let (core_a, _host_a) = boot_test_core(&dir.path().join("core-a"));
    let (core_b, _host_b) = boot_test_core(&dir.path().join("core-b"));
    let (token_a, bound_a, resolved_a) =
        capture_and_bind(&core_a.db, &core_a.secrets, backend_a.as_ref(), lib.clone());
    let (token_b, bound_b, resolved_b) =
        capture_and_bind(&core_b.db, &core_b.secrets, backend_b.as_ref(), lib.clone());

    seed_book_with_files(
        &core_a.db,
        "book-quota-1",
        BookFormat::Epub,
        "Quota Book",
        "Author Q",
        b"PK\x03\x04quota-epub-bytes",
        None,
        15,
        Some("epubcfi(/6/2!/1)"),
    );

    // 1. Quota upload error surfaces `WorkerState::Error` + `"quota_exceeded"` (NOT Idle/None!).
    let prov_a = build_provider(
        Arc::clone(&backend_a),
        resolved_a.clone(),
        lib.clone(),
        Arc::clone(&bound_a),
        dir.path().join("stage-a"),
    );
    let session_a = core_a
        .sync_worker
        .attach(
            token_a.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a,
            default_fast_worker_config(),
        )
        .unwrap();

    // First flush stages the blob/chunks/manifest locally.
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(10), false);
    let summary = load_staged_generation_summary(&core_a.db, &token_a.destination)
        .unwrap()
        .expect("staged generation must exist");
    shared.set_upload_error(
        &summary.manifest_key,
        IcloudTransferErrorKind::QuotaExceeded,
        "icloud_quota_exceeded",
    );
    let FlushOutcome::Completed(quota_st) =
        core_a.sync_worker.flush_now(Duration::from_secs(10), false)
    else {
        panic!("flush failed");
    };
    assert_eq!(quota_st.state, WorkerState::Error);
    assert_eq!(quota_st.last_error_code.as_deref(), Some("quota_exceeded"));
    assert!(!quota_st.verified_complete);

    // Clear quota error and confirm uploads.
    shared.clear_upload_error(&summary.manifest_key);
    shared.confirm_all_staged_uploads();
    let FlushOutcome::Completed(ok_st) =
        core_a.sync_worker.flush_now(Duration::from_secs(10), true)
    else {
        panic!("retry flush failed");
    };
    assert_eq!(ok_st.state, WorkerState::Idle);
    assert!(ok_st.verified_complete);

    // 2. Same-account `AccountCheck` queued alongside a local edit + `flush_now`
    //    MUST NOT prematurely satisfy `flush_now` before the edit reconciles!
    books::do_update_reading_progress(
        "book-quota-1",
        77,
        Some("epubcfi(/6/2!/77)"),
        &core_a.db,
    )
    .unwrap();
    assert!(core_a
        .sync_worker
        .handle_account_notification_for_session(session_a));
    let FlushOutcome::Completed(_) = core_a.sync_worker.flush_now(Duration::from_secs(10), false)
    else {
        panic!("flush failed");
    };
    assert!(
        load_staged_generation_summary(&core_a.db, &token_a.destination)
            .unwrap()
            .is_some(),
        "flush_now must have run a real reconcile pass (staging gen 2) rather than completing early on AccountCheck!"
    );
    shared.confirm_all_staged_uploads();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(10), false);

    // 3. Backed-off evicted download on Device B is IMMEDIATELY retried when
    //    `worker.flush_now(..., true)` (`ManualRetry`) bypasses scheduler backoff!
    let epub_digest = Sha256Digest::from_bytes(b"PK\x03\x04quota-epub-bytes");
    let blob_key = ObjectKey::blob(lib.clone(), epub_digest);
    backend_b.mark_evicted(&blob_key);
    backend_b.set_download_error(&blob_key, IcloudTransferErrorKind::Offline, "offline");

    let clock = Arc::new(AtomicI64::new(50_000));
    let clock_c = Arc::clone(&clock);
    let prov_b = IcloudProvider::new(
        Arc::clone(&backend_b),
        resolved_b,
        lib.clone(),
        bound_b,
        dir.path().join("stage-b"),
        IcloudProviderConfig {
            max_concurrent_downloads: 2,
            min_free_space_bytes: 1_024,
            download_initial_backoff_ms: 600_000,
            download_max_backoff_ms: 600_000,
            clock_ms: Arc::new(move || clock_c.load(Ordering::Acquire)),
        },
    )
    .unwrap();
    core_b
        .sync_worker
        .attach(
            token_b,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_b,
            default_fast_worker_config(),
        )
        .unwrap();

    // First pass triggers download failure -> scheduler backs off for 600s!
    let _ = core_b.sync_worker.flush_now(Duration::from_secs(10), false);
    backend_b.clear_download_error(&blob_key);
    backend_b.clear_download_requests();

    // Normal flush while still inside 600s backoff does NOT re-request download.
    let _ = core_b.sync_worker.flush_now(Duration::from_secs(10), false);
    assert!(
        backend_b.download_requests().is_empty(),
        "normal flush should respect scheduler backoff"
    );

    // ManualRetry (`force_retry = true`) MUST bypass scheduler backoff immediately!
    let _ = core_b.sync_worker.flush_now(Duration::from_secs(10), true);
    assert!(
        !backend_b.download_requests().is_empty(),
        "ManualRetry flush_now(..., true) MUST bypass DownloadRequestScheduler backoff!"
    );

    core_a.shutdown();
    core_b.shutdown();
}

#[test]
fn secondary_scan_mode_mixing_and_provider_draft_rejection_fail_closed() {
    use crate::sync::publish::{check_remote_compatibility_and_forks, merge_verified_remote_peer};

    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-mode-mix");
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-mix", 1)));
    let (core, _host) = boot_test_core(&dir.path().join("core"));
    let (token, bound, resolved) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());
    let mut prov = build_provider(
        Arc::clone(&backend),
        resolved,
        lib.clone(),
        bound,
        dir.path().join("stage"),
    );

    // Build a syntactically valid `unencrypted_test_draft` generation for a
    // competing remote writer.
    let rogue_writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let replica = Replica::new(rogue_writer, 0, ReplicaState::new()).unwrap();
    let draft_gen = encode_writer_generation_with_mode(
        &lib,
        rogue_writer,
        1,
        replica.state(),
        ProtectionMode::UnencryptedTestDraft,
    )
    .unwrap();

    // 1. Defense-in-depth: `IcloudProvider::put_immutable` directly rejects
    //    `unencrypted_test_draft` manifests and chunks, AND `put_immutable_file`
    //    rejects any non-Blob key (preventing draft manifests via the file route)!
    assert!(matches!(
        prov.put_immutable(&draft_gen.manifest_key, &draft_gen.manifest_bytes),
        Err(ProviderError::LocalSource { ref detail, .. })
            if detail == "draft_protection_mode_rejected_in_icloud_provider"
    ));
    let draft_file = dir.path().join("draft-manifest.json");
    fs::write(&draft_file, &draft_gen.manifest_bytes).unwrap();
    let draft_meta = ObjectMeta::from_bytes(&draft_gen.manifest_bytes);
    assert!(matches!(
        prov.put_immutable_file(&draft_gen.manifest_key, &draft_file, &draft_meta),
        Err(ProviderError::LocalSource { ref detail, .. })
            if detail == "put_immutable_file_requires_blob_key"
    ));

    // 2. Inject the rogue `unencrypted_test_draft` objects directly onto disk
    //    (simulating a misbehaving peer) and confirm `check_remote_compatibility_and_forks`
    //    fails closed with ProtectionModeMismatch and pauses the destination!
    let docs = shared.container_root().join("Documents");
    for chunk in &draft_gen.chunks {
        let p = docs.join(chunk.chunk_ref.object_key.as_str());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &chunk.bytes).unwrap();
        shared.confirm_upload(&chunk.chunk_ref.object_key);
    }
    let mp = docs.join(draft_gen.manifest_key.as_str());
    fs::create_dir_all(mp.parent().unwrap()).unwrap();
    fs::write(&mp, &draft_gen.manifest_bytes).unwrap();
    shared.confirm_upload(&draft_gen.manifest_key);

    let err_compat = check_remote_compatibility_and_forks(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &prov,
    )
    .unwrap_err();
    assert!(
        err_compat.to_string().contains("protection mode")
            || err_compat.to_string().contains("unsupported"),
        "compatibility scan must fail closed on draft mode, got {err_compat:?}"
    );
    assert_eq!(
        load_destination(&core.db, &token.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::PausedUnsupported
    );

    // 3. Exercise the TRUE secondary scan branch (`publish/durable.rs:4542`
    //    inside `merge_verified_remote_peer`): hide the rogue manifest during
    //    scan 1 (`check_remote_compatibility_and_forks`) and reveal it right
    //    after scan 1 returns so scan 2 (`verify_and_reconstruct_remote_branch`)
    //    catches the newly visible `unencrypted_test_draft` manifest fail-closed!
    struct RevealAfterFirstListProvider {
        inner: IcloudProvider<InjectedIcloudBackend>,
        backend: Arc<InjectedIcloudBackend>,
        hidden_key: ObjectKey,
        list_calls: AtomicUsize,
    }
    impl SyncObjectProvider for RevealAfterFirstListProvider {
        fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
            self.inner.put_immutable(key, bytes)
        }
        fn put_immutable_file(
            &mut self,
            key: &ObjectKey,
            path: &Path,
            expected: &ObjectMeta,
        ) -> ProviderResult<PutOutcome> {
            self.inner.put_immutable_file(key, path, expected)
        }
        fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
            self.inner.confirmation_status(key)
        }
        fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
            self.inner.head(key)
        }
        fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
            self.inner.get(key)
        }
        fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
            self.inner.get_to_file(key, dest)
        }
        fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
            let n = self.list_calls.fetch_add(1, Ordering::AcqRel);
            let res = self.inner.list_prefix(prefix);
            if n == 0 {
                // Scan 1 passed on clean container -> reveal rogue draft manifest for scan 2!
                self.backend.restore_to_listing(&self.hidden_key);
            }
            res
        }
        fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
            self.inner.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
        ) -> ProviderResult<bool> {
            self.inner.verify_complete_writer_manifest_coverage(
                writer_prefix,
                visible_confirmed_manifests,
                accounted_staged_manifests,
            )
        }
        fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
            self.inner.has_unresolved_placeholders(library_prefix)
        }
        fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
            self.inner.unresolved_discovery_reason(library_prefix)
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            self.inner.discover_sibling_libraries()
        }
    }

    let (core2, _host2) = boot_test_core(&dir.path().join("core2"));
    let (token2, _, _) =
        capture_and_bind(&core2.db, &core2.secrets, backend.as_ref(), lib.clone());
    backend.omit_from_listing(&draft_gen.manifest_key);
    let reveal_prov = RevealAfterFirstListProvider {
        inner: prov,
        backend: Arc::clone(&backend),
        hidden_key: draft_gen.manifest_key.clone(),
        list_calls: AtomicUsize::new(0),
    };
    let err_merge = merge_verified_remote_peer(
        &core2.db,
        &token2,
        PublicationRuntimeMode::Production,
        &reveal_prov,
        rogue_writer,
    )
    .unwrap_err();
    assert!(
        reveal_prov.list_calls.load(Ordering::Acquire) >= 2,
        "must reach the secondary scan after initial check passed"
    );
    assert!(
        err_merge.to_string().contains("protection mode")
            || err_merge.to_string().contains("unsupported"),
        "secondary scan in merge_verified_remote_peer must fail closed on draft mode, got {err_merge:?}"
    );
    assert_eq!(
        load_destination(&core2.db, &token2.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::PausedUnsupported
    );

    core.shutdown();
    core2.shutdown();
}

#[test]
fn indeterminate_account_checker_fails_closed_mid_flight_and_attach_handles_startup_notifications() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-indet-01");
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-indet", 1)));
    let (core, _host) = boot_test_core(&dir.path().join("core"));
    let (token, bound, resolved) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());

    seed_book_with_files(
        &core.db,
        "book-indet-1",
        BookFormat::Epub,
        "Indeterminate Book",
        "Author I",
        b"PK\x03\x04indeterminate-bytes",
        None,
        10,
        Some("epubcfi(/6/2!/1)"),
    );

    // Part A: Injected failed account_checker during an in-flight write barrier
    // MUST fail closed immediately (NOT queue AccountCheck as if Matched!),
    // aborting the write with zero files written and `WorkerState::Error`.
    let (tx_w, rx_w) = std::sync::mpsc::channel();
    let entered_w = Arc::new(Mutex::new(Some(tx_w)));
    let release_w = Arc::new(Barrier::new(2));
    let entered_w_h = Arc::clone(&entered_w);
    let release_w_h = Arc::clone(&release_w);
    backend.set_coord_write_hook(Some(Arc::new(move |_p| {
        if let Some(tx) = entered_w_h.lock().unwrap().take() {
            let _ = tx.send(());
            release_w_h.wait();
        }
        None
    })));

    let prov1 = build_provider(
        Arc::clone(&backend),
        resolved.clone(),
        lib.clone(),
        Arc::clone(&bound),
        dir.path().join("stage-1"),
    );
    core.sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov1,
            default_fast_worker_config(),
        )
        .unwrap();

    core.sync_worker.trigger_manual_sync();
    rx_w.recv_timeout(Duration::from_secs(3))
        .expect("worker must enter coordinate_write barrier");

    // Inject an indeterminate account-token error and fire account notification!
    backend.set_account_token_error(Some(IcloudError::TokenArchiveError {
        code: "keychain_unavailable".to_string(),
    }));
    backend.fire_account_change();
    assert_eq!(core.sync_worker.status().state, WorkerState::Error);
    assert_eq!(
        core.sync_worker.status().last_error_code.as_deref(),
        Some("token_archive_error")
    );

    release_w.wait();
    assert_eq!(
        core.sync_worker.shutdown(Duration::from_secs(2)),
        ShutdownOutcome::Clean
    );
    backend.set_coord_write_hook(None);
    backend.set_account_token_error(None);

    let lib_dir = shared
        .container_root()
        .join("Documents")
        .join("v2")
        .join("libraries")
        .join(lib.as_str());
    let mut files_found = Vec::new();
    fn walk_any(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk_any(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
    }
    walk_any(&lib_dir, &mut files_found);
    assert!(
        files_found.is_empty(),
        "indeterminate identity error mid-flight MUST abort write with zero files written"
    );

    // Part B: Notification fired DURING `start_system_observers` inside `attach`
    // MUST NOT be discarded as unknown session!
    let worker_for_hook = Arc::clone(&core.sync_worker);
    let backend_for_hook = Arc::clone(&backend);
    backend.set_observer_start_hook(Some(Arc::new(move || {
        // Sign out and notify the session being attached right inside startup!
        backend_for_hook.set_account(None);
        // ActiveRuntime is already installed before `start_system_observers`,
        // so `is_active()` is true and session invalidation sees it!
        assert!(worker_for_hook.is_active());
    })));
    // Use a wrapper that invokes the passed `on_account_change` callback right
    // inside `start_system_observers` to exercise the exact startup race!
    struct NotifyDuringStartProvider {
        inner: IcloudProvider<InjectedIcloudBackend>,
        backend: Arc<InjectedIcloudBackend>,
    }
    impl SyncObjectProvider for NotifyDuringStartProvider {
        fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
            self.inner.put_immutable(key, bytes)
        }
        fn put_immutable_file(
            &mut self,
            key: &ObjectKey,
            path: &Path,
            expected: &ObjectMeta,
        ) -> ProviderResult<PutOutcome> {
            self.inner.put_immutable_file(key, path, expected)
        }
        fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
            self.inner.confirmation_status(key)
        }
        fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
            self.inner.head(key)
        }
        fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
            self.inner.get(key)
        }
        fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
            self.inner.get_to_file(key, dest)
        }
        fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
            self.inner.list_prefix(prefix)
        }
        fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
            self.inner.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
        ) -> ProviderResult<bool> {
            self.inner.verify_complete_writer_manifest_coverage(
                writer_prefix,
                visible_confirmed_manifests,
                accounted_staged_manifests,
            )
        }
        fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
            self.inner.has_unresolved_placeholders(library_prefix)
        }
        fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
            self.inner.unresolved_discovery_reason(library_prefix)
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            self.inner.discover_sibling_libraries()
        }
    }
    impl SyncWorkerProvider for NotifyDuringStartProvider {
        fn provider_name(&self) -> &'static str {
            self.inner.provider_name()
        }
        fn bound_library_id(&self) -> &LibraryId {
            self.inner.bound_library_id()
        }
        fn is_native_production_backend(&self) -> bool {
            self.inner.is_native_production_backend()
        }
        fn verify_account_live(&self) -> Result<(), IcloudError> {
            self.inner.verify_account_live()
        }
        fn cancellation_flag(&self) -> Arc<AtomicBool> {
            self.inner.cancellation_flag()
        }
        fn cancel_transfers(&self) {
            self.inner.cancel_transfers();
        }
        fn reset_cancellation(&self) {
            self.inner.reset_cancellation();
        }
        fn set_force_download_retry(&self, force: bool) {
            self.inner.set_force_download_retry(force);
        }
        fn account_checker(
            &self,
        ) -> Arc<dyn Fn() -> Result<AccountVerification, IcloudError> + Send + Sync> {
            self.inner.account_checker()
        }
        fn start_system_observers(
            &self,
            on_account_change: Arc<dyn Fn() + Send + Sync>,
            on_remote_change: Arc<dyn Fn() + Send + Sync>,
        ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
            let h = self
                .inner
                .start_system_observers(Arc::clone(&on_account_change), on_remote_change)?;
            // Fire sign-out notification right inside observer startup!
            self.backend.set_account(None);
            on_account_change();
            Ok(h)
        }
        fn verify_or_pause_account_in_db(
            &self,
            db: &Db,
            secrets: &Secrets,
            token: &BindingToken,
        ) -> Result<AccountVerification, IcloudError> {
            self.inner.verify_or_pause_account_in_db(db, secrets, token)
        }
    }

    backend.set_observer_start_hook(None);
    backend.set_account(Some(SimulatedAccountToken::new("acct-indet", 1)));
    let prov2 = NotifyDuringStartProvider {
        inner: build_provider(
            Arc::clone(&backend),
            resolved,
            lib,
            bound,
            dir.path().join("stage-2"),
        ),
        backend: Arc::clone(&backend),
    };
    let attach_res = core.sync_worker.attach(
        token.clone(),
        PublicationRuntimeMode::Production,
        &consent_ok(),
        prov2,
        default_fast_worker_config(),
    );
    assert_eq!(
        attach_res,
        Err(IcloudError::Cancelled),
        "sign-out notification during observer startup must cancel attach immediately"
    );
    assert_eq!(
        core.sync_worker.status().state,
        WorkerState::PausedAccountMismatch
    );
    assert_eq!(backend.active_observer_count(), 0);

    core.shutdown();
}

#[test]
fn discovery_separates_unrelated_evicted_blobs_from_manifest_and_pre_gather_guards() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-disc-sep");
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-disc", 1)));
    let (core, _host) = boot_test_core(&dir.path().join("core"));
    let (token, bound, resolved) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());
    let mut prov = build_provider(
        Arc::clone(&backend),
        resolved,
        lib.clone(),
        bound,
        dir.path().join("stage"),
    );

    seed_book_with_files(
        &core.db,
        "book-disc-1",
        BookFormat::Epub,
        "Discovery Book",
        "Author D",
        b"PK\x03\x04disc-book-bytes",
        None,
        10,
        Some("epubcfi(/6/2!/1)"),
    );

    // 1. Pre-gather absence on a fresh container (`Documents/v2/libraries/` does
    //    NOT exist yet!) MUST refuse publication until initial metadata
    //    gathering finishes!
    assert!(!shared.container_root().join("Documents").exists());
    backend.set_metadata_gathering_finished(false);
    let err_pre_gather = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(
        err_pre_gather.to_string().contains("incomplete_discovery"),
        "pre-gather absence must block dirty local publication, got {err_pre_gather:?}"
    );
    backend.set_metadata_gathering_finished(true);

    // Initial publish & confirm succeeds cleanly.
    let _ = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    shared.confirm_all_staged_uploads();
    let r_init = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(r_init.verified_complete);

    // 2. Place an unrelated evicted unreferenced blob AND a `migrations/`
    //    `.icloud` placeholder inside the bound library -> a dirty page turn
    //    MUST STILL publish, confirm, and reach `verified_complete == true`!
    let docs = shared.container_root().join("Documents");
    let lib_docs = docs.join("v2").join("libraries").join(lib.as_str());
    let old_blob_key = ObjectKey::blob(lib.clone(), Sha256Digest::from_bytes(b"unreferenced-old"));
    let old_blob_path = docs.join(old_blob_key.as_str());
    fs::create_dir_all(old_blob_path.parent().unwrap()).unwrap();
    fs::write(&old_blob_path, b"unreferenced-old").unwrap();
    shared.confirm_upload(&old_blob_key);
    backend.mark_evicted(&old_blob_key);

    let mig_dir = lib_docs.join("migrations");
    fs::create_dir_all(&mig_dir).unwrap();
    fs::write(
        mig_dir.join(".sha256-2222222222222222222222222222222222222222222222222222222222222222.json.icloud"),
        b"placeholder",
    )
    .unwrap();

    books::do_update_reading_progress(
        "book-disc-1",
        45,
        Some("epubcfi(/6/2!/45)"),
        &core.db,
    )
    .unwrap();
    let r_stage = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(matches!(
        r_stage.publish,
        PublishCycleOutcome::StagedPendingConfirmation { .. }
    ));
    shared.confirm_all_staged_uploads();
    let r_conf = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(
        r_conf.verified_complete,
        "unrelated evicted blob + migrations placeholder MUST NOT block page-turn publication"
    );

    // 3. Unknown / stale peer manifest placeholder MUST block dirty local publication!
    let peer_writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let peer_rep = Replica::new(peer_writer, 0, ReplicaState::new()).unwrap();
    let peer_gen = encode_writer_generation_with_mode(
        &lib,
        peer_writer,
        1,
        peer_rep.state(),
        ProtectionMode::ProviderManaged,
    )
    .unwrap();
    let peer_mp = docs.join(peer_gen.manifest_key.as_str());
    fs::create_dir_all(peer_mp.parent().unwrap()).unwrap();
    fs::write(&peer_mp, &peer_gen.manifest_bytes).unwrap();
    shared.confirm_upload(&peer_gen.manifest_key);
    backend.mark_stale_downloaded(&peer_gen.manifest_key);

    books::do_update_reading_progress(
        "book-disc-1",
        60,
        Some("epubcfi(/6/2!/60)"),
        &core.db,
    )
    .unwrap();
    let err_stale_manifest = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(
        err_stale_manifest
            .to_string()
            .contains("unresolved_manifest_placeholder"),
        "stale manifest placeholder MUST block dirty local publication, got {err_stale_manifest:?}"
    );
    backend.materialize_download(&peer_gen.manifest_key);

    // 4. Failed sibling discovery (`discover_sibling_libraries` returning Err)
    //    MUST NOT be swallowed by Step 5 and MUST block dirty local publication!
    struct FailSiblingDiscoveryProvider<'a>(&'a mut IcloudProvider<InjectedIcloudBackend>);
    impl SyncObjectProvider for FailSiblingDiscoveryProvider<'_> {
        fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
            self.0.put_immutable(key, bytes)
        }
        fn put_immutable_file(
            &mut self,
            key: &ObjectKey,
            path: &Path,
            expected: &ObjectMeta,
        ) -> ProviderResult<PutOutcome> {
            self.0.put_immutable_file(key, path, expected)
        }
        fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
            self.0.confirmation_status(key)
        }
        fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
            self.0.head(key)
        }
        fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
            self.0.get(key)
        }
        fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
            self.0.get_to_file(key, dest)
        }
        fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
            self.0.list_prefix(prefix)
        }
        fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
            self.0.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &std::collections::BTreeMap<ObjectKey, ObjectMeta>,
        ) -> ProviderResult<bool> {
            self.0.verify_complete_writer_manifest_coverage(
                writer_prefix,
                visible_confirmed_manifests,
                accounted_staged_manifests,
            )
        }
        fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
            self.0.has_unresolved_placeholders(library_prefix)
        }
        fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
            self.0.unresolved_discovery_reason(library_prefix)
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            Err(ProviderError::Transient {
                key: Box::new(ObjectKey::blob(
                    self.0.library_id().clone(),
                    Sha256Digest::from_bytes(&[]),
                )),
                reason: "sibling_discovery_failed_injected".to_string(),
            })
        }
    }
    let mut fail_sib_prov = FailSiblingDiscoveryProvider(&mut prov);
    let err_sib = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut fail_sib_prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(
        err_sib
            .to_string()
            .contains("sibling_discovery_failed_injected"),
        "failed sibling discovery must block dirty publication and never be swallowed, got {err_sib:?}"
    );

    // Also prove backend `list_tree` failure on `discover_sibling_libraries_detailed`
    // records an unresolved discovery issue instead of leaving it cleared!
    backend.fail_next_list_tree(IcloudError::Io {
        code: "injected_list_tree_err".to_string(),
    });
    assert!(prov.discover_sibling_libraries_detailed().is_err());
    assert!(prov
        .unresolved_discovery_reason(&ObjectKey::library_prefix(&lib))
        .is_some_and(|r| r.contains("sibling_discovery_failed")));

    core.shutdown();
}

#[test]
fn disconnect_propagates_db_errors_and_timeouts_and_shutdown_bounds_blocked_attach() {
    let dir = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(dir.path().join("icloud")).unwrap();
    let lib = lib_id("lib-disc-err");
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-disc-err", 1)));
    let (core, host) = boot_test_core(&dir.path().join("core"));
    let (token, bound, resolved) =
        capture_and_bind(&core.db, &core.secrets, backend.as_ref(), lib.clone());

    // Part A: Blocked DB mutex during `disconnect(120ms)` -> returns bounded
    // timeout error, NEVER claims `WorkerState::Disconnected`, preserves retry
    // path so subsequent `disconnect` succeeds once DB unlocks!
    let prov_a = build_provider(
        Arc::clone(&backend),
        resolved.clone(),
        lib.clone(),
        Arc::clone(&bound),
        dir.path().join("stage-a"),
    );
    core.sync_worker
        .attach(
            token.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_a,
            default_fast_worker_config(),
        )
        .unwrap();

    let (tx_locked, rx_locked) = std::sync::mpsc::channel();
    let release_db = Arc::new(Barrier::new(2));
    let release_db_t = Arc::clone(&release_db);
    let db_holder = core.db.clone();
    let locker_thread = std::thread::spawn(move || {
        let _guard = db_holder.conn.lock().unwrap();
        let _ = tx_locked.send(());
        release_db_t.wait();
    });
    rx_locked
        .recv_timeout(Duration::from_secs(2))
        .expect("locker thread must acquire db.conn");

    host.clear();
    let t0 = Instant::now();
    let disc_timeout = core.sync_worker.disconnect(Duration::from_millis(120));
    let elapsed = t0.elapsed();
    assert!(
        matches!(disc_timeout, Err(IcloudError::Io { ref code }) if code == "disconnect_timed_out"),
        "blocked DB disconnect must return disconnect_timed_out, got {disc_timeout:?}"
    );
    assert!(
        elapsed < Duration::from_millis(700),
        "blocked DB disconnect must stay bounded, took {elapsed:?}"
    );
    assert_eq!(core.sync_worker.status().state, WorkerState::Error);
    assert!(
        host.events()
            .iter()
            .all(|(_, p)| p.get("state").and_then(|v| v.as_str()) != Some("disconnected")),
        "timed-out disconnect must NEVER emit Disconnected"
    );

    release_db.wait();
    locker_thread.join().unwrap();

    // Retry disconnect now that DB is free -> succeeds and marks Disconnected!
    assert!(wait_until(Duration::from_secs(2), || {
        core.sync_worker.disconnect(Duration::from_secs(2)).is_ok()
    }));
    assert_eq!(core.sync_worker.status().state, WorkerState::Disconnected);
    assert_eq!(
        load_destination(&core.db, &token.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Disconnected
    );

    // Part B: Failed SQLite update during `disconnect` -> propagates error,
    // does NOT emit `Disconnected`, keeps SQLite active, and retry succeeds
    // once the fault clears!
    let (core_b, host_b) = boot_test_core(&dir.path().join("core-b"));
    let (token_b, bound_b, resolved_b) =
        capture_and_bind(&core_b.db, &core_b.secrets, backend.as_ref(), lib.clone());
    let bound_b_clone = Arc::clone(&bound_b);
    let resolved_b_clone = resolved_b.clone();
    let prov_b = build_provider(
        Arc::clone(&backend),
        resolved_b,
        lib.clone(),
        bound_b,
        dir.path().join("stage-b"),
    );
    core_b
        .sync_worker
        .attach(
            token_b.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_b,
            default_fast_worker_config(),
        )
        .unwrap();

    core_b
        .db
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_sync_dest_disconnect
             BEFORE UPDATE ON sync_destinations
             WHEN NEW.status = 'disconnected'
             BEGIN
               SELECT RAISE(ABORT, 'injected_disconnect_update_failure');
             END;",
        )
        .unwrap();
    host_b.clear();
    let disc_err = core_b.sync_worker.disconnect(Duration::from_secs(2));
    assert!(
        matches!(disc_err, Err(IcloudError::DurableState { .. })),
        "failed DB update during disconnect must propagate error, got {disc_err:?}"
    );
    assert_eq!(core_b.sync_worker.status().state, WorkerState::Error);
    assert!(
        host_b
            .events()
            .iter()
            .all(|(_, p)| p.get("state").and_then(|v| v.as_str()) != Some("disconnected")),
        "failed DB disconnect must NEVER emit Disconnected"
    );
    assert_eq!(
        load_destination(&core_b.db, &token_b.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Active
    );

    // Clear fault, then verify that a pending disconnect retry blocked on the
    // DB writer reserves `Stopping` and refuses concurrent `attach()` BEFORE
    // finishing cleanly!
    core_b
        .db
        .conn
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_sync_dest_disconnect;")
        .unwrap();
    let (tx_b_lock, rx_b_lock) = std::sync::mpsc::channel();
    let release_b_db = Arc::new(Barrier::new(2));
    let release_b_db_t = Arc::clone(&release_b_db);
    let db_b_holder = core_b.db.clone();
    let locker_b = std::thread::spawn(move || {
        let _guard = db_b_holder.conn.lock().unwrap();
        let _ = tx_b_lock.send(());
        release_b_db_t.wait();
    });
    rx_b_lock
        .recv_timeout(Duration::from_secs(2))
        .expect("locker_b must acquire db.conn");

    let worker_b_retry = Arc::clone(&core_b.sync_worker);
    let retry_disc_thread =
        std::thread::spawn(move || worker_b_retry.disconnect(Duration::from_secs(2)));
    assert!(
        wait_until(Duration::from_secs(2), || core_b.sync_worker.is_stopping()),
        "pending disconnect retry must hold RuntimeSlot::Stopping while blocked on DB"
    );
    let prov_b_overlap = build_provider(
        Arc::clone(&backend),
        resolved_b_clone,
        lib.clone(),
        bound_b_clone,
        dir.path().join("stage-b-overlap"),
    );
    let retry_overlap_err = core_b
        .sync_worker
        .attach(
            token_b.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_b_overlap,
            default_fast_worker_config(),
        )
        .unwrap_err();
    assert!(
        matches!(retry_overlap_err, IcloudError::Io { ref code } if code == "previous_worker_still_stopping"),
        "attach during blocked pending disconnect retry must fail with previous_worker_still_stopping, got {retry_overlap_err:?}"
    );
    release_b_db.wait();
    locker_b.join().unwrap();
    assert_eq!(
        retry_disc_thread.join().unwrap().unwrap(),
        ShutdownOutcome::NotRunning
    );
    assert_eq!(core_b.sync_worker.status().state, WorkerState::Disconnected);
    assert_eq!(
        load_destination(&core_b.db, &token_b.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Disconnected
    );

    // Part C: `shutdown(120ms)` during `attach` blocked inside
    // `start_system_observers` -> returns `ShutdownOutcome::TimedOut` strictly
    // within bound (NO deadlock on lifecycle_lock!), and releasing the barrier
    // lets `attach` tear down cleanly with `Err(Cancelled)`!
    let (core_c, _host_c) = boot_test_core(&dir.path().join("core-c"));
    let (token_c, bound_c, resolved_c) =
        capture_and_bind(&core_c.db, &core_c.secrets, backend.as_ref(), lib.clone());
    let (tx_start, rx_start) = std::sync::mpsc::channel();
    let entered_start = Arc::new(Mutex::new(Some(tx_start)));
    let release_start = Arc::new(Barrier::new(2));
    let entered_s_h = Arc::clone(&entered_start);
    let release_s_h = Arc::clone(&release_start);
    backend.set_observer_start_hook(Some(Arc::new(move || {
        if let Some(tx) = entered_s_h.lock().unwrap().take() {
            let _ = tx.send(());
            release_s_h.wait();
        }
    })));

    let prov_c = build_provider(
        Arc::clone(&backend),
        resolved_c,
        lib.clone(),
        bound_c,
        dir.path().join("stage-c"),
    );
    let worker_attach = Arc::clone(&core_c.sync_worker);
    let attach_thread = std::thread::spawn(move || {
        worker_attach.attach(
            token_c,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_c,
            default_fast_worker_config(),
        )
    });

    rx_start
        .recv_timeout(Duration::from_secs(2))
        .expect("attach must enter observer_start_hook");

    let t_shut = Instant::now();
    let shut_out = core_c.sync_worker.shutdown(Duration::from_millis(120));
    let shut_elapsed = t_shut.elapsed();
    assert_eq!(shut_out, ShutdownOutcome::TimedOut);
    assert!(
        shut_elapsed < Duration::from_millis(700),
        "shutdown during blocked attach must stay bounded, took {shut_elapsed:?}"
    );

    release_start.wait();
    assert_eq!(attach_thread.join().unwrap(), Err(IcloudError::Cancelled));
    assert_eq!(backend.active_observer_count(), 0);
    backend.set_observer_start_hook(None);

    // Part D: `disconnect()` after `shutdown()` (no active runtime and no
    // pending disconnect token) MUST return `Ok(NotRunning)` WITHOUT setting
    // `WorkerState::Disconnected` or emitting a `disconnected` event, leaving
    // SQLite `Active`!
    let (core_d, host_d) = boot_test_core(&dir.path().join("core-d"));
    let (token_d, bound_d, resolved_d) =
        capture_and_bind(&core_d.db, &core_d.secrets, backend.as_ref(), lib.clone());
    let prov_d = build_provider(
        Arc::clone(&backend),
        resolved_d.clone(),
        lib.clone(),
        Arc::clone(&bound_d),
        dir.path().join("stage-d"),
    );
    core_d
        .sync_worker
        .attach(
            token_d.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_d,
            default_fast_worker_config(),
        )
        .unwrap();
    assert_eq!(
        core_d.sync_worker.shutdown(Duration::from_secs(2)),
        ShutdownOutcome::Clean
    );
    host_d.clear();
    assert_eq!(
        core_d.sync_worker.disconnect(Duration::from_secs(2)).unwrap(),
        ShutdownOutcome::NotRunning
    );
    assert_eq!(core_d.sync_worker.status().state, WorkerState::Disabled);
    assert!(
        host_d
            .events()
            .iter()
            .all(|(_, p)| p.get("state").and_then(|v| v.as_str()) != Some("disconnected")),
        "disconnect after shutdown with no pending token must NEVER emit Disconnected"
    );
    assert_eq!(
        load_destination(&core_d.db, &token_d.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Active
    );

    // Part E: Stale-token supersession during `disconnect()` (SQLite row was
    // superseded by a newer active binding_epoch while worker held an older
    // token) MUST return `Err(DurableState)` and NEVER falsely claim
    // `WorkerState::Disconnected`!
    let prov_e = build_provider(
        Arc::clone(&backend),
        resolved_d,
        lib.clone(),
        bound_d,
        dir.path().join("stage-e"),
    );
    core_d
        .sync_worker
        .attach(
            token_d.clone(),
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_e,
            default_fast_worker_config(),
        )
        .unwrap();
    core_d
        .db
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE sync_destinations SET binding_epoch = binding_epoch + 1 WHERE provider = ?1 AND library_id = ?2",
            rusqlite::params![token_d.destination.provider, token_d.destination.library_id.as_str()],
        )
        .unwrap();
    host_d.clear();
    let superseded_err = core_d.sync_worker.disconnect(Duration::from_secs(2));
    assert!(
        matches!(superseded_err, Err(IcloudError::DurableState { ref code }) if code == "disconnect_superseded_or_still_active"),
        "superseded active binding must return DurableState error, got {superseded_err:?}"
    );
    assert_eq!(core_d.sync_worker.status().state, WorkerState::Error);
    assert!(
        host_d
            .events()
            .iter()
            .all(|(_, p)| p.get("state").and_then(|v| v.as_str()) != Some("disconnected")),
        "superseded disconnect must NEVER emit Disconnected"
    );
    assert_eq!(
        load_destination(&core_d.db, &token_d.destination)
            .unwrap()
            .unwrap()
            .status,
        DestinationStatus::Active
    );

    // Part F: Block existing provider's `verify_or_pause_account_in_db`
    // preflight via `backend.set_account_token_hook`, testing BOTH stop
    // actions (`shutdown()` and `disconnect()`):
    //   1. `shutdown()` cancels preflight cleanly with zero active runtime,
    //      zero observers, zero launch pass, while preserving the SQLite
    //      binding as `Active` at its original epoch/generation.
    //   2. `disconnect()` cancels preflight AND durably disconnects the SQLite
    //      row (`status == Disconnected`, `!is_active`, generation 0),
    //      publishes `WorkerState::Disconnected`, and refuses reattach with
    //      the old token.
    let (core_f, _host_f) = boot_test_core(&dir.path().join("core-f"));
    let (token_f, bound_f, resolved_f) =
        capture_and_bind(&core_f.db, &core_f.secrets, backend.as_ref(), lib.clone());
    seed_book_with_files(
        &core_f.db,
        "book-preflight-abort",
        BookFormat::Epub,
        "Preflight Book",
        "Author P",
        b"PK\x03\x04preflight-abort-bytes",
        None,
        5,
        Some("epubcfi(/6/2!/1)"),
    );

    // F1: `shutdown()` during blocked `verify_or_pause_account_in_db`.
    let prov_f1 = build_provider(
        Arc::clone(&backend),
        resolved_f.clone(),
        lib.clone(),
        Arc::clone(&bound_f),
        dir.path().join("stage-f1"),
    );
    let (tx_pf1, rx_pf1) = std::sync::mpsc::channel();
    let tx_pf1_slot = Arc::new(Mutex::new(Some(tx_pf1)));
    let release_pf1 = Arc::new(Barrier::new(2));
    let tx_pf1_h = Arc::clone(&tx_pf1_slot);
    let release_pf1_h = Arc::clone(&release_pf1);
    backend.set_account_token_hook(Some(Arc::new(move || {
        if let Some(tx) = tx_pf1_h.lock().unwrap().take() {
            let _ = tx.send(());
            release_pf1_h.wait();
        }
    })));
    let worker_f1 = Arc::clone(&core_f.sync_worker);
    let token_f1 = token_f.clone();
    let attach_f1_thread = std::thread::spawn(move || {
        worker_f1.attach(
            token_f1,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_f1,
            SyncWorkerConfig {
                run_launch_pass: true,
                ..default_fast_worker_config()
            },
        )
    });
    rx_pf1
        .recv_timeout(Duration::from_secs(2))
        .expect("attach must enter verify_or_pause_account_in_db preflight (shutdown case)");

    let shut_f_out = core_f.sync_worker.shutdown(Duration::from_millis(120));
    assert_eq!(shut_f_out, ShutdownOutcome::TimedOut);

    release_pf1.wait();
    assert_eq!(
        attach_f1_thread.join().unwrap(),
        Err(IcloudError::Cancelled),
        "shutdown during preflight must cancel attach before installing worker"
    );
    backend.set_account_token_hook(None);
    assert!(!core_f.sync_worker.is_active());
    assert_eq!(backend.active_observer_count(), 0);
    assert_eq!(core_f.sync_worker.status().state, WorkerState::Disabled);
    assert_eq!(core_f.sync_worker.status().completed_passes, 0);
    let row_after_shut = load_destination(&core_f.db, &token_f.destination)
        .unwrap()
        .unwrap();
    assert!(row_after_shut.is_active);
    assert_eq!(row_after_shut.status, DestinationStatus::Active);
    assert_eq!(row_after_shut.binding_epoch, token_f.binding_epoch);
    assert!(load_staged_generation_summary(&core_f.db, &token_f.destination)
        .unwrap()
        .is_none());

    // F2: `disconnect()` during blocked `verify_or_pause_account_in_db`.
    let prov_f2 = build_provider(
        Arc::clone(&backend),
        resolved_f.clone(),
        lib.clone(),
        Arc::clone(&bound_f),
        dir.path().join("stage-f2"),
    );
    let (tx_pf2, rx_pf2) = std::sync::mpsc::channel();
    let tx_pf2_slot = Arc::new(Mutex::new(Some(tx_pf2)));
    let release_pf2 = Arc::new(Barrier::new(2));
    let tx_pf2_h = Arc::clone(&tx_pf2_slot);
    let release_pf2_h = Arc::clone(&release_pf2);
    backend.set_account_token_hook(Some(Arc::new(move || {
        if let Some(tx) = tx_pf2_h.lock().unwrap().take() {
            let _ = tx.send(());
            release_pf2_h.wait();
        }
    })));
    let worker_f2 = Arc::clone(&core_f.sync_worker);
    let token_f2 = token_f.clone();
    let attach_f2_thread = std::thread::spawn(move || {
        worker_f2.attach(
            token_f2,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_f2,
            SyncWorkerConfig {
                run_launch_pass: true,
                ..default_fast_worker_config()
            },
        )
    });
    rx_pf2
        .recv_timeout(Duration::from_secs(2))
        .expect("attach must enter verify_or_pause_account_in_db preflight (disconnect case)");

    let disc_f_out = core_f
        .sync_worker
        .disconnect(Duration::from_millis(120))
        .unwrap();
    assert_eq!(disc_f_out, ShutdownOutcome::TimedOut);

    release_pf2.wait();
    assert_eq!(
        attach_f2_thread.join().unwrap(),
        Err(IcloudError::Cancelled),
        "disconnect during preflight must cancel attach before installing worker"
    );
    backend.set_account_token_hook(None);
    assert!(!core_f.sync_worker.is_active());
    assert_eq!(backend.active_observer_count(), 0);
    assert_eq!(core_f.sync_worker.status().state, WorkerState::Disconnected);
    assert_eq!(core_f.sync_worker.status().completed_passes, 0);
    let row_after_disc = load_destination(&core_f.db, &token_f.destination)
        .unwrap()
        .unwrap();
    assert!(!row_after_disc.is_active);
    assert_eq!(row_after_disc.status, DestinationStatus::Disconnected);
    assert_eq!(row_after_disc.binding_epoch, token_f.binding_epoch + 1);
    assert!(load_staged_generation_summary(&core_f.db, &token_f.destination)
        .unwrap()
        .is_none());

    // Subsequent reattach with the disconnected token MUST fail closed.
    let prov_f3 = build_provider(
        Arc::clone(&backend),
        resolved_f,
        lib,
        bound_f,
        dir.path().join("stage-f3"),
    );
    let stale_err = core_f
        .sync_worker
        .attach(
            token_f,
            PublicationRuntimeMode::Production,
            &consent_ok(),
            prov_f3,
            default_fast_worker_config(),
        )
        .unwrap_err();
    assert!(
        matches!(stale_err, IcloudError::DurableState { ref code } if code == "stale_binding_on_attach"),
        "reattach after preflight disconnect must fail with stale_binding_on_attach, got {stale_err:?}"
    );

    core.shutdown();
    core_b.shutdown();
    core_c.shutdown();
    core_d.shutdown();
    core_f.shutdown();
}
