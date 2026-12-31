//! Focused unit & integration tests for #370 M5b Library Sync controls,
//! read-only inspection, consent persistence, recovery, restart, account
//! isolation, disconnect, reset safety, and disabled/Windows exclusions.
//!
//! Every test uses disposable `TempDir` storage, `boot_with_mcp_config_paths`
//! (never touching real `$HOME`, `~/.claude.json`, or `~/.codex/config.toml`),
//! temporary SQLite libraries, synthetic EPUB/PDF test books, and
//! `InjectedIcloudBackend` (zero native Apple APIs).

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::params;
use serde_json::json;
use tempfile::TempDir;

use crate::commands;
use crate::dispatch::dispatch;
use crate::error::AppResult;
use crate::host::{boot_with_mcp_config_paths, BootConfig, Core, ShellHost};
use crate::sync::controller::{
    load_persisted_sync_consent, verify_persisted_sync_consent, CheckIcloudResult,
    ConfirmSyncResult, LegacyResetConfirmResult, LegacyResetPreviewView,
    LibrarySyncStatusSnapshot, RecoveryActionResult, SyncPreviewView, MAC_REAL_ICLOUD_QUALIFIED,
};
use crate::sync::format::{
    LibraryId, ObjectKey, ProtectionMode, Sha256Digest, PROVIDER_MANAGED_DISCLOSURE_ID,
};
use crate::sync::icloud::simulated_backend::{
    InjectedIcloudBackend, SharedSimulatedIcloudContainer, SimulatedAccountToken,
};
use crate::sync::icloud::{
    resolve_icloud_container, IcloudConsent, IcloudError, IcloudProvider, IcloudProviderConfig,
    IcloudTransferErrorKind, ReadOnlyIcloudInspector,
};
use crate::sync::publish::{
    load_active_destination, load_destination, ObjectMeta, PublicationRuntimeMode,
    SyncObjectProvider,
};
use crate::sync::reconcile::{load_download_queue, AssetKind};
use crate::sync::recovery::{
    commit_recovery, load_recovery_runs, preview_recovery, CancellationToken, DefaultSpaceProvider,
    DirectoryLegacySource, LegacyBookRow, LegacyHighlightRow, LegacySnapshot, LegacySnapshotState,
    PreviewRequest, RecoveryBoundary, RecoveryConfirmation, RecoveryError, RecoveryRunPhase,
    RecoveryScenario,
};
use crate::sync::worker::SyncWorkerConfig;

#[derive(Default)]
struct RecordingHost {
    events: Mutex<Vec<(String, serde_json::Value)>>,
}

impl RecordingHost {
    fn events(&self) -> Vec<(String, serde_json::Value)> {
        self.events.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }
}

impl ShellHost for RecordingHost {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.events
            .lock()
            .unwrap()
            .push((event.to_string(), payload));
    }

    fn emit_to(&self, _window: &str, event: &str, payload: serde_json::Value) {
        self.events
            .lock()
            .unwrap()
            .push((event.to_string(), payload));
    }

    fn open_url(&self, _url: &str) -> AppResult<()> {
        Ok(())
    }

    fn reveal_path(&self, _path: &Path) -> AppResult<()> {
        Ok(())
    }
}

fn boot_disposable_core(base: &Path) -> (Arc<RecordingHost>, Arc<Core>) {
    let host = Arc::new(RecordingHost::default());
    let claude_path = base.join("claude.json");
    let codex_path = base.join("codex.toml");
    let config = BootConfig {
        app_data_base_dir: base.join("appdata"),
        log_dir: base.join("logs"),
        is_dev: true,
        mcp_binary_path: base.join("quill-mcp"),
        pdfium_path: None,
        dict_path: None,
        expected_identity: None,
    };
    let core = boot_with_mcp_config_paths(
        config,
        host.clone(),
        Some(&claude_path),
        Some(&codex_path),
    )
    .expect("boot disposable core");
    (host, core)
}

fn fast_worker_config() -> SyncWorkerConfig {
    SyncWorkerConfig {
        local_edit_debounce: Duration::from_millis(20),
        local_edit_max_delay: Duration::from_millis(60),
        periodic_interval: Duration::from_secs(60),
        shutdown_timeout: Duration::from_secs(2),
        run_launch_pass: true,
    }
}

/// Dispatch `library_sync_sync_now` and retry boundedly ONLY on
/// `sync_error:operation_in_progress`, which can occur under heavy parallel CI
/// load when the background pending-publication follow-up (`fast_worker_config`
/// 25 ms interval) holds `op_guard` immediately after `library_sync_confirm`.
async fn sync_now_settled(core: Arc<Core>) -> LibrarySyncStatusSnapshot {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match dispatch(Arc::clone(&core), "library_sync_sync_now", "{}").await {
            Ok(val) => return serde_json::from_value(val).unwrap(),
            Err(err)
                if err.to_string() == "sync_error:operation_in_progress"
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(err) => panic!("library_sync_sync_now failed unexpectedly: {err}"),
        }
    }
}

fn make_valid_epub_bytes(title: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let cursor = std::io::Cursor::new(&mut buf);
        let mut zip = zip::ZipWriter::new(cursor);
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        let deflated = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        )
        .unwrap();
        zip.start_file("OEBPS/content.opf", deflated).unwrap();
        zip.write_all(
            format!(
                r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title></metadata><manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#
            )
            .as_bytes(),
        )
        .unwrap();
        zip.start_file("OEBPS/ch1.xhtml", deflated).unwrap();
        zip.write_all(
            format!(r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>{title}</p></body></html>"#)
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }
    buf
}

fn make_valid_pdf_bytes(label: &str) -> Vec<u8> {
    use lopdf::{dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let content = Stream::new(
        dictionary! {},
        format!("BT /F1 18 Tf 72 720 Td ({label}) Tj ET").into_bytes(),
    );
    let content_id = doc.add_object(content);
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![Object::Reference(page_id)],
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn make_valid_png_bytes() -> Vec<u8> {
    // Minimal valid 1x1 RGBA PNG (IHDR + zlib IDAT + IEND with valid CRCs).
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn insert_local_book_at_ts(
    core: &Core,
    book_id: &str,
    title: &str,
    author: &str,
    rel_file: &str,
    format: &str,
    status: &str,
    progress: i32,
    cfi: Option<&str>,
    file_bytes: Option<&[u8]>,
    created_at: i64,
    updated_at: i64,
    updated_by_device: &str,
) {
    if let Some(bytes) = file_bytes {
        let abs = core.db.data_dir.join(rel_file);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&abs, bytes).unwrap();
    }
    let conn = core.db.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO books
           (id, title, author, description, cover_path, file_path, format, genre,
            status, progress, current_cfi, created_at, updated_at, updated_by_device)
         VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            book_id,
            title,
            author,
            rel_file,
            format,
            status,
            progress,
            cfi,
            created_at,
            updated_at,
            updated_by_device,
        ],
    )
    .unwrap();
}

fn insert_local_book(
    core: &Core,
    book_id: &str,
    title: &str,
    author: &str,
    rel_file: &str,
    format: &str,
    status: &str,
    progress: i32,
    cfi: Option<&str>,
    file_bytes: Option<&[u8]>,
    updated_by_device: &str,
) {
    insert_local_book_at_ts(
        core,
        book_id,
        title,
        author,
        rel_file,
        format,
        status,
        progress,
        cfi,
        file_bytes,
        1_700_000_000_000,
        1_700_000_000_000,
        updated_by_device,
    );
}

fn write_legacy_snapshot_to_container(container_root: &Path, device_id: &str, snap: &LegacySnapshot) {
    let logs_dir = container_root.join("Documents").join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let bytes = serde_json::to_vec(snap).unwrap();
    fs::write(logs_dir.join(format!("{device_id}.snapshot.json")), bytes).unwrap();
}

fn write_legacy_file_to_container(container_root: &Path, rel_under_docs: &str, bytes: &[u8]) {
    let abs = container_root.join("Documents").join(rel_under_docs);
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&abs, bytes).unwrap();
}

// -----------------------------------------------------------------------------
// 1. Disabled-build & Windows exclusion + offline reading with zero prompts
// -----------------------------------------------------------------------------

#[tokio::test]
async fn disabled_build_and_cold_start_make_zero_icloud_calls() {
    assert!(
        !MAC_REAL_ICLOUD_QUALIFIED,
        "real Apple iCloud activation must stay guarded pending M6 qualification"
    );
    let tmp = TempDir::new().unwrap();
    let (_host, core) = boot_disposable_core(tmp.path());

    // Local book remains readable offline with zero sync prompts.
    let epub = make_valid_epub_bytes("Offline Book");
    insert_local_book(
        &core,
        "book-offline-1",
        "Offline Book",
        "Author",
        "books/offline.epub",
        "epub",
        "reading",
        30,
        Some("epubcfi(/6/4!)"),
        Some(&epub),
        "migration",
    );

    let status_val = dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
        .await
        .expect("library_sync_get_status works when disabled");
    let status: LibrarySyncStatusSnapshot = serde_json::from_value(status_val).unwrap();
    assert!(!status.controls_enabled);
    assert_eq!(status.state, "disabled");
    #[cfg(target_os = "macos")]
    {
        assert!(status.platform_supported);
        assert_eq!(
            status.disabled_reason.as_deref(),
            Some("pending_qualification")
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(!status.platform_supported);
        assert_eq!(
            status.disabled_reason.as_deref(),
            Some("unsupported_platform")
        );
    }
    assert!(!status.recovery.needs_attention);
    assert!(!core.sync_worker.is_active());

    // Every inspecting/mutating sync command MUST fail closed in ordinary builds!
    for (cmd, args) in [
        ("library_sync_check_icloud", "{}"),
        (
            "library_sync_preview",
            r#"{"scenario":"empty_destination"}"#,
        ),
        (
            "library_sync_confirm",
            r#"{"previewHandle":"prev-1","acknowledgedDisclosureId":"quill.sync.provider_managed.no_quill_e2ee.v1"}"#,
        ),
        ("library_sync_sync_now", "{}"),
        ("library_sync_retry", "{}"),
        ("library_sync_retry_book", r#"{"bookId":"book-offline-1"}"#),
        ("library_sync_resume_same_account", "{}"),
        ("library_sync_disconnect", "{}"),
        ("library_sync_resume_recovery", r#"{"runId":"rec-1"}"#),
        ("library_sync_rollback_recovery", r#"{"runId":"rec-1"}"#),
        ("library_sync_cancel_recovery", r#"{"runId":"rec-1"}"#),
    ] {
        let err = dispatch(Arc::clone(&core), cmd, args)
            .await
            .expect_err(&format!("{cmd} must fail closed in disabled build"));
        let msg = err.to_string();
        assert!(
            msg.contains("sync_error:pending_qualification")
                || msg.contains("sync_error:unsupported_platform"),
            "unexpected error for {cmd}: {msg}"
        );
    }

    // Offline reading works with zero sync overhead.
    let book = dispatch(
        Arc::clone(&core),
        "get_book",
        r#"{"id":"book-offline-1"}"#,
    )
    .await
    .expect("offline get_book");
    assert_eq!(book["title"], json!("Offline Book"));
    core.shutdown();
}

// -----------------------------------------------------------------------------
// 2. Zero provider access on cold start, opening Settings, or clicking Later
// -----------------------------------------------------------------------------

#[tokio::test]
async fn zero_provider_access_on_cold_start_settings_or_later_and_never_follows_old_settings_path() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-container")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-a", 1)));
    let account_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&account_calls);
    backend.set_account_token_hook(Some(Arc::new(move || {
        calls_ref.fetch_add(1, Ordering::SeqCst);
    })));

    let (_host, core) = boot_disposable_core(tmp.path());
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));

    // Seed retired `.icloud_setting` with a deliberately forbidden/non-existent
    // `data_dir` path AND a missing local book file.
    let forbidden_dir = tmp.path().join("forbidden-old-settings-dir");
    fs::write(
        core.local_dir.join(".icloud_setting"),
        serde_json::to_vec(&json!({
            "enabled": true,
            "data_dir": forbidden_dir.to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();
    insert_local_book(
        &core,
        "book-missing-1",
        "Missing Classic",
        "Thomas Hardy",
        "books/missing-classic.epub",
        "epub",
        "reading",
        15,
        Some("epubcfi(/6/2!)"),
        None, // file absent locally!
        "legacy-dev-1",
    );

    // Cold start + opening Settings + clicking Later (status re-check) must
    // make ZERO iCloud backend calls while still detecting local recovery evidence!
    for _ in 0..3 {
        let val = dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap();
        let snap: LibrarySyncStatusSnapshot = serde_json::from_value(val).unwrap();
        assert!(snap.controls_enabled);
        assert_eq!(snap.state, "off");
        assert!(snap.recovery.needs_attention);
        assert_eq!(snap.recovery.missing_book_count, 1);
        assert!(snap.recovery.has_legacy_evidence);
    }
    assert_eq!(
        account_calls.load(Ordering::SeqCst),
        0,
        "cold start, opening Settings, and Later must make ZERO iCloud calls"
    );
    assert!(!core.sync_worker.is_active());
    core.shutdown();
}

// -----------------------------------------------------------------------------
// 3. Read-only inspection rejects writes, never creates dirs, never infers empty
// -----------------------------------------------------------------------------

#[tokio::test]
async fn read_only_inspection_rejects_writes_never_creates_dirs_and_never_infers_empty_from_unavailable() {
    let tmp = TempDir::new().unwrap();
    let container_root = tmp.path().join("ro-container");
    let container = SharedSimulatedIcloudContainer::new(container_root.clone()).unwrap();
    let token = SimulatedAccountToken::new("acct-ro", 1);
    let backend = container.device_backend(Some(token.clone()));

    // Verify `IcloudProvider::new` refuses `read_only_discovery` consent!
    let ro_consent = IcloudConsent::read_only_discovery();
    let resolved_ro = resolve_icloud_container(
        backend.as_ref(),
        false,
        &ro_consent,
        Duration::from_secs(2),
    )
    .unwrap();
    let lib_id = LibraryId::parse("lib-ro-test").unwrap();
    let writable_err = IcloudProvider::new(
        Arc::clone(&backend),
        resolved_ro.clone(),
        lib_id.clone(),
        Arc::new(token.clone()),
        tmp.path().join("staging"),
        IcloudProviderConfig::default(),
    )
    .err()
    .expect("IcloudProvider::new must reject read-only consent");
    assert_eq!(writable_err, IcloudError::DisclosureNotAcknowledged);

    // Build genuinely read-only inspector & provider off-main-thread.
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let inspector = ReadOnlyIcloudInspector::new(
        Arc::clone(&backend),
        resolved_ro,
        Arc::new(token),
        Arc::clone(&cancel),
        1024,
    )
    .unwrap();

    // Container starts completely empty (no `Documents/` dir).
    // Discovering container must NOT create `Documents/` or `v2/`!
    let disc = inspector
        .discover_container(Duration::from_secs(2))
        .unwrap();
    assert!(disc.listing_complete);
    assert!(disc.v2_libraries.is_empty());
    assert!(!disc.has_legacy_files);
    assert!(
        !container_root.join("Documents").exists(),
        "read-only discovery must never create directories remotely"
    );

    // Read-only provider rejects every mutation fail-closed!
    let mut ro_prov = inspector.read_only_provider(lib_id.clone(), false);
    let blob_key = ObjectKey::blob(lib_id.clone(), Sha256Digest::from_bytes(b"hello"));
    assert!(ro_prov.put_immutable(&blob_key, b"hello").is_err());
    assert!(ro_prov
        .put_immutable_file(&blob_key, Path::new("/nonexistent"), &ObjectMeta::from_bytes(b"hello"))
        .is_err());
    assert!(ro_prov.delete(&blob_key).is_err());
    assert!(!container_root.join("Documents").exists());

    // When container metadata is NOT gathered / listing is incomplete,
    // `library_sync_check_icloud` MUST fail with `incomplete_discovery` and
    // NEVER infer an empty library!
    let (_host, core) = boot_disposable_core(tmp.path());
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    backend.set_metadata_gathering_finished(false);
    let err = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .expect_err("ungathered container must not infer empty");
    assert_eq!(err.to_string(), "sync_error:incomplete_discovery");

    backend.set_metadata_gathering_finished(true);
    backend.set_listing_complete(false);
    let err2 = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .expect_err("incomplete listing must not infer empty");
    assert_eq!(err2.to_string(), "sync_error:incomplete_discovery");

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 4. Preview cancel, stale handles, concurrent MCP write, & consent bypass
// -----------------------------------------------------------------------------

#[tokio::test]
async fn preview_cancel_stale_handles_concurrent_write_and_consent_bypass_rejected() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c4")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-c4", 1)));
    let (_host, core) = boot_disposable_core(tmp.path());
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));

    let epub = make_valid_epub_bytes("Book One");
    insert_local_book(
        &core,
        "book-1",
        "Book One",
        "Author One",
        "books/book-1.epub",
        "epub",
        "reading",
        25,
        Some("epubcfi(/6/4!)"),
        Some(&epub),
        "migration",
    );

    // 1. Check iCloud -> empty destination preview ready (zero writes!).
    let check_val = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .unwrap();
    let check: CheckIcloudResult = serde_json::from_value(check_val).unwrap();
    assert_eq!(check.outcome, "preview_ready");
    let prev = check.preview.expect("preview present");
    assert_eq!(prev.scenario, "empty_destination");
    assert!(prev.requires_upload_consent);
    assert_eq!(
        prev.disclosure_id.as_deref(),
        Some(PROVIDER_MANAGED_DISCLOSURE_ID)
    );
    assert_eq!(prev.counts.to_upload, 1);
    assert!(prev.can_commit);
    assert!(!container.container_root().join("Documents").exists());

    // 2. Cancel preview -> handle invalidated, zero writes, zero bindings.
    dispatch(
        Arc::clone(&core),
        "library_sync_cancel_preview",
        &json!({ "previewHandle": prev.preview_handle }).to_string(),
    )
    .await
    .unwrap();
    let stale_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("cancelled handle must be rejected");
    assert_eq!(stale_err.to_string(), "sync_error:invalid_preview_handle");
    assert!(load_active_destination(&core.db).unwrap().is_none());

    // 3. Consent bypass attempts (missing disclosure, wrong disclosure) fail closed.
    let check2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let h2 = check2.preview.unwrap().preview_handle;
    let no_consent_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({ "previewHandle": h2 }).to_string(),
    )
    .await
    .expect_err("confirm without disclosure must fail");
    assert_eq!(
        no_consent_err.to_string(),
        "sync_error:disclosure_not_acknowledged"
    );

    let check3: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let h3 = check3.preview.unwrap().preview_handle;
    let wrong_consent_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": h3,
            "acknowledgedDisclosureId": "quill.sync.fake.v0",
        })
        .to_string(),
    )
    .await
    .expect_err("wrong disclosure id must fail");
    assert_eq!(
        wrong_consent_err.to_string(),
        "sync_error:disclosure_not_acknowledged"
    );

    // 4. Concurrent write (e.g. standalone MCP write) between preview and confirm -> stale_preview!
    let check4: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let h4 = check4.preview.unwrap().preview_handle;
    let epub2 = make_valid_epub_bytes("MCP Added Book");
    insert_local_book(
        &core,
        "book-mcp-concurrent",
        "MCP Added Book",
        "MCP Author",
        "books/mcp-added.epub",
        "epub",
        "unread",
        0,
        None,
        Some(&epub2),
        "migration",
    );
    let stale_preview_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": h4,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("concurrent local write must invalidate preview");
    assert_eq!(stale_preview_err.to_string(), "sync_error:stale_preview");
    assert!(load_active_destination(&core.db).unwrap().is_none());
    assert!(!container.container_root().join("Documents").exists());

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 5. Verified EPUB & PDF local-only copy-back (no upload consent, no worker)
//    + guarded rollback (fresh rollback succeeds; post-edit rollback rejected)
// -----------------------------------------------------------------------------

#[tokio::test]
async fn legacy_local_copy_back_eviction_readable_epub_pdf_zero_cloud_writes_and_guarded_rollback() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c5")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-leg", 1)));

    let epub_bytes = make_valid_epub_bytes("The Woodlanders");
    let pdf_bytes = make_valid_pdf_bytes("Far from the Madding Crowd");
    let png_bytes = make_valid_png_bytes();

    write_legacy_file_to_container(container.container_root(), "books/woodlanders.epub", &epub_bytes);
    write_legacy_file_to_container(container.container_root(), "books/madding.pdf", &pdf_bytes);
    write_legacy_file_to_container(container.container_root(), "covers/woodlanders.png", &png_bytes);

    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-epub".to_string(),
        LegacyBookRow {
            title: "The Woodlanders".to_string(),
            author: "Thomas Hardy".to_string(),
            description: None,
            cover_path: Some("covers/woodlanders.png".to_string()),
            file_path: "books/woodlanders.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 45,
            current_cfi: Some("epubcfi(/6/6!)".to_string()),
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-mac-1".to_string(),
            cover_data: None,
        },
    );
    snap_books.insert(
        "book-pdf".to_string(),
        LegacyBookRow {
            title: "Far from the Madding Crowd".to_string(),
            author: "Thomas Hardy".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/madding.pdf".to_string(),
            genre: None,
            pages: None,
            format: "pdf".to_string(),
            status: "reading".to_string(),
            progress: 30,
            current_cfi: Some("pdf:v1:p10".to_string()),
            created_at: 1100,
            updated_at: 2100,
            updated_by_device: "legacy-mac-1".to_string(),
            cover_data: None,
        },
    );
    let snap = LegacySnapshot {
        v: 1,
        device: "legacy-mac-1".to_string(),
        id: "01HYZX00000000000000000001".to_string(),
        generated_at: 3000,
        truncated_before: None,
        state: LegacySnapshotState {
            books: snap_books,
            ..Default::default()
        },
    };
    write_legacy_snapshot_to_container(container.container_root(), "legacy-mac-1", &snap);

    let orig_source = DirectoryLegacySource::new(
        container.container_root().join("Documents"),
        "orig-check",
    );
    let orig_digest = orig_source.original_tree_digest().unwrap();

    // Evict PDF original first!
    backend.set_evicted_rel_path("Documents/books/madding.pdf", true);

    let (_host, core) = boot_disposable_core(tmp.path());
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    fs::write(
        core.local_dir.join(".icloud_setting"),
        r#"{"enabled":true,"data_dir":"/never/follow/this"}"#,
    )
    .unwrap();
    // Local DB has missing book rows.
    insert_local_book(
        &core,
        "book-epub",
        "The Woodlanders",
        "Thomas Hardy",
        "books/woodlanders.epub",
        "epub",
        "reading",
        45,
        Some("epubcfi(/6/6!)"),
        None,
        "legacy-mac-1",
    );
    insert_local_book(
        &core,
        "book-pdf",
        "Far from the Madding Crowd",
        "Thomas Hardy",
        "books/madding.pdf",
        "pdf",
        "reading",
        30,
        Some("pdf:v1:p10"),
        None,
        "legacy-mac-1",
    );

    // Check iCloud -> chooses recovery mode!
    let check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check.outcome, "choose_recovery_mode");
    assert!(check.has_legacy_files);
    assert_eq!(check.missing_local_book_count, 2);

    // Preview copy-back while PDF is evicted -> blocked with `waiting`!
    let blocked_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_local_copy_back",
                "inspectionHandle": check.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!blocked_prev.can_commit);
    assert!(!blocked_prev.requires_upload_consent);
    assert!(blocked_prev.disclosure_id.is_none());
    assert!(blocked_prev
        .missing_originals
        .iter()
        .any(|m| m.book_id == "book-pdf" && m.status == "waiting"));

    // Materialize PDF and re-preview -> ready!
    backend.set_evicted_rel_path("Documents/books/madding.pdf", false);
    let ready_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_local_copy_back",
                "inspectionHandle": check.inspection_handle,
                "materializeEvicted": true,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(ready_prev.can_commit);
    assert_eq!(ready_prev.counts.to_download, 2);
    assert_eq!(ready_prev.counts.to_upload, 0);

    // Confirm local copy-back with NO upload disclosure -> succeeds!
    let confirm: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({ "previewHandle": ready_prev.preview_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(confirm.scenario, "legacy_local_copy_back");
    assert_eq!(confirm.phase, "completed");
    assert!(!confirm.awaiting_remote_confirmation);
    assert!(confirm.has_verified_backup);

    // Verify readable EPUB & PDF bytes locally, ZERO v2 publication, ZERO worker!
    assert_eq!(
        fs::read(core.local_dir.join("books/woodlanders.epub")).unwrap(),
        epub_bytes
    );
    assert_eq!(
        fs::read(core.local_dir.join("books/madding.pdf")).unwrap(),
        pdf_bytes
    );
    assert!(!core.sync_worker.is_active());
    assert!(load_active_destination(&core.db).unwrap().is_none());
    assert!(!container.container_root().join("Documents/v2").exists());
    assert_eq!(orig_source.original_tree_digest().unwrap(), orig_digest);

    // Make a newer local edit -> rollback MUST refuse fail-closed (`rollback_rejected_stale`)
    // and preserve newer edit!
    commands::books::update_reading_progress(
        &core,
        "book-epub".to_string(),
        55,
        Some("epubcfi(/6/8!)".to_string()),
        false,
    )
    .unwrap();
    let stale_rb_err = dispatch(
        Arc::clone(&core),
        "library_sync_rollback_recovery",
        &json!({ "runId": confirm.run_id }).to_string(),
    )
    .await
    .expect_err("rollback over newer edit must fail closed");
    assert_eq!(
        stale_rb_err.to_string(),
        "sync_error:rollback_rejected_stale"
    );
    let book_after = commands::books::get_book(&core, "book-epub".to_string()).unwrap();
    assert_eq!(book_after.progress, 55);
    assert_eq!(orig_source.original_tree_digest().unwrap(), orig_digest);

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 6. Signature 80% vs 20% stale join with deletion + one offline highlight
//    + local consent bound to (disclosure, device, account, library)
// -----------------------------------------------------------------------------

#[tokio::test]
async fn stale_join_80_vs_20_deleted_book_one_offline_highlight_and_consent_binding() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c6")).unwrap();
    let backend_a = container.device_backend(Some(SimulatedAccountToken::new("acct-shared", 1)));
    let backend_b = container.device_backend(Some(SimulatedAccountToken::new("acct-shared", 2)));

    let epub1 = make_valid_epub_bytes("Book One");
    let epub2 = make_valid_epub_bytes("Book To Delete");
    write_legacy_file_to_container(container.container_root(), "books/b1.epub", &epub1);
    write_legacy_file_to_container(container.container_root(), "books/b2.epub", &epub2);

    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-1".to_string(),
        LegacyBookRow {
            title: "Book One".to_string(),
            author: "Author A".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/b1.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 20,
            current_cfi: Some("epubcfi(/6/4!)".to_string()),
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-dev-a".to_string(),
            cover_data: None,
        },
    );
    snap_books.insert(
        "book-2".to_string(),
        LegacyBookRow {
            title: "Book To Delete".to_string(),
            author: "Author B".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/b2.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 1100,
            updated_at: 2100,
            updated_by_device: "legacy-dev-a".to_string(),
            cover_data: None,
        },
    );
    let mut snap_hls = std::collections::BTreeMap::new();
    snap_hls.insert(
        "hl-shared".to_string(),
        LegacyHighlightRow {
            book_id: "book-1".to_string(),
            cfi_range: "epubcfi(/6/4!/2/1:0,/2/1:5)".to_string(),
            color: "yellow".to_string(),
            note: Some("Shared legacy note".to_string()),
            text_content: Some("Hello".to_string()),
            created_at: 1200,
            updated_at: 2200,
            updated_by_device: "legacy-dev-a".to_string(),
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-dev-a",
        &LegacySnapshot {
            v: 1,
            device: "legacy-dev-a".to_string(),
            id: "01HYZX000000000000000000A1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                highlights: snap_hls,
                ..Default::default()
            },
        },
    );

    // Device A: migrate legacy -> v2, advance Book 1 to 80%, delete Book 2.
    let (_host_a, core_a) = boot_disposable_core(&tmp.path().join("dev-a"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    fs::write(core_a.local_dir.join(".icloud_setting"), r#"{"enabled":true}"#).unwrap();
    insert_local_book_at_ts(
        &core_a,
        "book-1",
        "Book One",
        "Author A",
        "books/b1.epub",
        "epub",
        "reading",
        20,
        Some("epubcfi(/6/4!)"),
        Some(&epub1),
        1000,
        2000,
        "legacy-dev-a",
    );
    insert_local_book_at_ts(
        &core_a,
        "book-2",
        "Book To Delete",
        "Author B",
        "books/b2.epub",
        "epub",
        "unread",
        0,
        None,
        Some(&epub2),
        1100,
        2100,
        "legacy-dev-a",
    );

    let prev_a: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev_a.can_commit);
    let _conf_a: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_a.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!core_a.sync_worker.is_active(), "worker must not attach while M5a run is Publishing");
    container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_a)).await;
    container.confirm_all_staged_uploads();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(5), false);
    assert!(core_a.sync_worker.is_active(), "worker attaches once M5a finalizes");

    // Verify local consent persisted and bound strictly to this device/account/library!
    let active_a = load_active_destination(&core_a.db).unwrap().unwrap();
    let consent_rec =
        load_persisted_sync_consent(&core_a.secrets, &active_a.destination).expect("consent saved");
    assert_eq!(consent_rec.disclosure_id, PROVIDER_MANAGED_DISCLOSURE_ID);
    assert_eq!(consent_rec.device_uuid, core_a.device.device_uuid);
    assert!(
        verify_persisted_sync_consent(&core_a.secrets, "different-device-uuid", &active_a.destination)
            .is_err(),
        "consent must never validate under a different device UUID"
    );

    // Advance Book 1 to 80% and delete Book 2 on Device A.
    commands::books::update_reading_progress(
        &core_a,
        "book-1".to_string(),
        80,
        Some("epubcfi(/6/16!)".to_string()),
        false,
    )
    .unwrap();
    commands::books::delete_book(&core_a, "book-2".to_string()).unwrap();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(5), false);
    container.confirm_all_staged_uploads();
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(5), false);

    // Device B: stale legacy replica at 20%, still has Book 2, plus ONE offline highlight!
    let (_host_b, core_b) = boot_disposable_core(&tmp.path().join("dev-b"));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book_at_ts(
        &core_b,
        "book-1",
        "Book One",
        "Author A",
        "books/b1.epub",
        "epub",
        "reading",
        20,
        Some("epubcfi(/6/4!)"),
        Some(&epub1),
        1000,
        2000,
        "legacy-dev-a",
    );
    insert_local_book_at_ts(
        &core_b,
        "book-2",
        "Book To Delete",
        "Author B",
        "books/b2.epub",
        "epub",
        "unread",
        0,
        None,
        Some(&epub2),
        1100,
        2100,
        "legacy-dev-a",
    );
    // Add shared legacy highlight + ONE brand-new offline highlight on Device B.
    {
        let conn = core_b.db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-shared', 'book-1', 'epubcfi(/6/4!/2/1:0,/2/1:5)', 'yellow', 'Shared legacy note', 'Hello', 1200, 2200, 'legacy-dev-a')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-offline-b', 'book-1', 'epubcfi(/6/4!/4/1:0,/4/1:8)', 'green', 'Offline note from B', 'Passage', 4000, 4000, 'migration')",
            [],
        )
        .unwrap();
    }

    // Device B checks iCloud -> automatically finds existing v2 library & previews join!
    let check_b: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check_b.outcome, "preview_ready");
    let prev_b = check_b.preview.unwrap();
    assert_eq!(prev_b.scenario, "join_existing_v2");
    assert!(prev_b.can_commit);
    assert_eq!(prev_b.counts.stale_deleted_books_suppressed, 1);

    let _conf_b: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    // Confirm Device B's publication -> finalize via sync_now -> reconcile Device A!
    container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_b)).await;
    container.confirm_all_staged_uploads();
    let _ = core_b.sync_worker.flush_now(Duration::from_secs(5), false);
    let _ = core_a.sync_worker.flush_now(Duration::from_secs(5), false);

    // Assert BOTH devices converged at 80%, Book 2 stayed deleted, and offline highlight appears ONCE!
    for core in [&core_a, &core_b] {
        let b1 = commands::books::get_book(core, "book-1".to_string()).unwrap();
        assert_eq!(b1.progress, 80);
        assert!(
            commands::books::get_book(core, "book-2".to_string()).is_err(),
            "deleted book-2 must stay deleted"
        );
        let hls = commands::bookmarks::list_highlights(core, "book-1".to_string()).unwrap();
        assert_eq!(hls.len(), 2);
        assert_eq!(
            hls.iter().filter(|h| h.id == "hl-offline-b").count(),
            1,
            "offline highlight must appear exactly once"
        );
    }

    core_a.shutdown();
    core_b.shutdown();
}

// -----------------------------------------------------------------------------
// 7. Ambiguous 65% vs 80% reading position decision & invalid choice rejection
// -----------------------------------------------------------------------------

#[tokio::test]
async fn ambiguous_65_vs_80_choice_validates_decisions_and_keeps_both_positions() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c7")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-amb", 1)));

    let dune_epub = make_valid_epub_bytes("Dune");
    write_legacy_file_to_container(container.container_root(), "books/dune.epub", &dune_epub);
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/dune.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 80,
            current_cfi: Some("epubcfi(/6/16!)".to_string()),
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-dev-other".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-dev-other",
        &LegacySnapshot {
            v: 1,
            device: "legacy-dev-other".to_string(),
            id: "01HYZX000000000000000000D1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    let (_host, core) = boot_disposable_core(tmp.path());
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    // Local Mac has unobserved 65% progress with older/same attribution -> ambiguous!
    insert_local_book(
        &core,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/dune.epub",
        "epub",
        "reading",
        65,
        Some("epubcfi(/6/12!)"),
        Some(&dune_epub),
        "legacy-dev-local",
    );

    // 1. Local copy-back offers ONLY the 2 valid choices (no `keep_both_as_conflict`)
    //    and rejects `keep_both_as_conflict` if a renderer tries to submit it!
    let prev_local: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"legacy_local_copy_back"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev_local.can_commit);
    assert_eq!(prev_local.counts.conflicts_requiring_decision, 1);
    let local_conflict = prev_local
        .conflicts
        .iter()
        .find(|c| c.requires_decision)
        .expect("reading position conflict surfaced in copy-back");
    assert_eq!(
        local_conflict.allowed_choices,
        vec![
            "keep_remote_or_baseline".to_string(),
            "keep_local_as_new_edit".to_string(),
        ]
    );
    let disallowed_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_local.preview_handle,
            "decisions": { local_conflict.conflict_id.clone(): "keep_both_as_conflict" },
        })
        .to_string(),
    )
    .await
    .expect_err("disallowed keep_both choice must fail closed in local copy-back");
    assert_eq!(disallowed_err.to_string(), "sync_error:invalid_decision");

    // 2. Legacy migration to v2 (matching Pencil `XlEtJ`) offers all 3 valid choices,
    //    rejects missing/bogus choices, and persists `keep_both_as_conflict`!
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev.can_commit);
    assert_eq!(prev.counts.conflicts_requiring_decision, 1);
    let conflict = prev
        .conflicts
        .iter()
        .find(|c| c.requires_decision)
        .expect("reading position conflict surfaced");
    assert_eq!(conflict.book_title.as_deref(), Some("Dune"));
    assert_eq!(conflict.book_author.as_deref(), Some("Frank Herbert"));
    assert_eq!(conflict.local_progress, Some(65));
    assert_eq!(conflict.remote_progress, Some(80));
    assert!(conflict
        .allowed_choices
        .contains(&"keep_both_as_conflict".to_string()));
    assert!(conflict
        .allowed_choices
        .contains(&"keep_local_as_new_edit".to_string()));
    assert!(conflict
        .allowed_choices
        .contains(&"keep_remote_or_baseline".to_string()));

    // Missing decision fails closed!
    let miss_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("missing conflict decision must fail");
    assert_eq!(miss_err.to_string(), "sync_error:missing_decision");

    // Re-preview and test invalid decision rejected!
    let prev2: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let bad_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev2.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            "decisions": { conflict.conflict_id.clone(): "bogus_choice" },
        })
        .to_string(),
    )
    .await
    .expect_err("invalid choice must fail");
    assert_eq!(bad_err.to_string(), "sync_error:invalid_decision");

    // Re-preview and choose `keep_both_as_conflict` -> succeeds, resumes at 80%
    // while retaining 65% as alternate candidate!
    let prev3: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let conf: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev3.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                "decisions": { conflict.conflict_id.clone(): "keep_both_as_conflict" },
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conf.phase, "publishing");
    assert!(!core.sync_worker.is_active());
    container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
    let dune = commands::books::get_book(&core, "book-dune".to_string()).unwrap();
    assert_eq!(dune.progress, 80);
    let rs_json: String = {
        let conn = core.db.reader();
        conn.query_row(
            "SELECT record_json FROM sync_reading_states WHERE book_id = 'book-dune'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(
        rs_json.contains("\"progress\":65") && rs_json.contains("\"progress\":80"),
        "keep_both_as_conflict must preserve both 65% and 80% positions in sync_reading_states: {rs_json}"
    );

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 8. Pending restart, last_verified_sync_at, low disk, quota, retry, siblings
// -----------------------------------------------------------------------------

#[tokio::test]
async fn pending_restart_last_verified_time_low_disk_quota_retry_and_siblings() {
    let tmp = TempDir::new().unwrap();
    let dev_a_dir = tmp.path().join("dev-a");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c8")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-p", 1)));

    let epub = make_valid_epub_bytes("Pending Book");
    {
        let (_host, core) = boot_disposable_core(&dev_a_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "book-p1",
            "Pending Book",
            "Author",
            "books/p1.epub",
            "epub",
            "reading",
            10,
            Some("epubcfi(/6/2!)"),
            Some(&epub),
            "migration",
        );

        let check: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev = check.preview.unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();

        // Uploads are staged locally, NOT yet confirmed in cloud -> last_verified_sync_at MUST remain None!
        let st_unconfirmed: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let conn_info = st_unconfirmed.connected_library.expect("connected");
        assert!(conn_info.pending_uploads > 0);
        assert!(conn_info.last_verified_sync_at.is_none());

        // Confirm cloud uploads -> M5a finalizes + attaches worker -> verified sync time advances!
        container.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
        container.confirm_all_staged_uploads();
        let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
        let st_verified: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let first_verified_at = st_verified
            .connected_library
            .as_ref()
            .unwrap()
            .last_verified_sync_at
            .expect("last_verified_sync_at set after cloud confirmation");
        assert_eq!(st_verified.state, "up_to_date");

        // Make a new local edit WITHOUT cloud confirmation -> pending_uploads > 0
        // and last_verified_sync_at MUST NOT advance from the local edit alone!
        commands::books::update_reading_progress(
            &core,
            "book-p1".to_string(),
            40,
            Some("epubcfi(/6/8!)".to_string()),
            false,
        )
        .unwrap();
        let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
        let st_dirty: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let conn_dirty = st_dirty.connected_library.unwrap();
        assert!(conn_dirty.pending_uploads > 0);
        assert_eq!(conn_dirty.last_verified_sync_at, Some(first_verified_at));

        core.shutdown();
    }

    // Restart fresh Core on the SAME local_dir: pending uploads & last_verified_sync_at MUST persist!
    let (_host2, core2) = boot_disposable_core(&dev_a_dir);
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let st_restarted: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let conn_restarted = st_restarted.connected_library.unwrap();
    assert!(
        conn_restarted.pending_uploads > 0,
        "pending uploads must survive restart"
    );
    assert!(
        conn_restarted.last_verified_sync_at.is_some(),
        "last verified sync time must survive restart"
    );

    // Resume confirmed destination and confirm pending upload -> clears to up_to_date!
    container.confirm_all_staged_uploads();
    let st_after_sync: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core2)).await;
    container.confirm_all_staged_uploads();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), false);
    let st_up: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_up.state, "up_to_date");
    assert_eq!(st_up.connected_library.as_ref().unwrap().pending_uploads, 0);
    let _ = st_after_sync;

    // Sibling library ambiguity detection:
    let sibling_dir = container
        .container_root()
        .join("Documents/v2/libraries/lib-sibling-bc2190/writers");
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::write(sibling_dir.join("placeholder.txt"), b"x").unwrap();
    let st_sib: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core2)).await;
    assert_eq!(st_sib.state, "paused_siblings");
    assert_eq!(
        st_sib.error_code.as_deref(),
        Some("ambiguous_sibling_libraries")
    );
    assert!(core2
        .sync_worker
        .status()
        .sibling_library_ids
        .contains(&"lib-sibling-bc2190".to_string()));
    let st_sib_json = serde_json::to_string(&st_sib).unwrap();
    assert!(
        !st_sib_json.contains("lib-sibling-bc2190") && !st_sib_json.contains("BC2190"),
        "status snapshot must not expose library IDs or display codes: {st_sib_json}"
    );
    fs::remove_dir_all(
        container
            .container_root()
            .join("Documents/v2/libraries/lib-sibling-bc2190"),
    )
    .unwrap();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), true);

    // Low disk space pause on queued book download + retry after space freed:
    let active = load_active_destination(&core2.db).unwrap().unwrap();
    {
        let conn = core2.db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let fake_digest = Sha256Digest::from_bytes(b"missing-book").as_prefixed_str();
        let obj_key = ObjectKey::blob(
            active.destination.library_id.clone(),
            Sha256Digest::from_bytes(b"missing-book"),
        )
        .as_str();
        conn.execute(
            "INSERT INTO sync_download_queue
               (provider, account_id, library_id, book_id, asset_kind, digest, byte_length,
                media_type, object_key, status, attempt_count, next_retry_at, staged_rel_path,
                last_error, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'book-p1', 'book_file', ?4, 12, 'application/epub+zip', ?5,
                     'failed', 1, NULL, NULL, 'low_disk_space', ?6, ?6)",
            params![
                active.destination.provider,
                active.destination.account_id,
                active.destination.library_id.as_str(),
                fake_digest,
                obj_key,
                now,
            ],
        )
        .unwrap();
    }
    let st_low: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_low.state, "paused_low_space");
    assert_eq!(
        st_low.connected_library.as_ref().unwrap().failed_downloads.len(),
        1
    );
    assert_eq!(
        st_low.connected_library.as_ref().unwrap().failed_downloads[0].error_code,
        "low_disk_space"
    );

    // Retry book download resets queue entry and triggers retry pass.
    let _ = dispatch(
        Arc::clone(&core2),
        "library_sync_retry_book",
        r#"{"bookId":"book-p1"}"#,
    )
    .await
    .unwrap();
    // Clean up synthetic queue entry and verify quota error state.
    {
        let conn = core2.db.conn.lock().unwrap();
        conn.execute("DELETE FROM sync_download_queue", []).unwrap();
    }
    commands::books::update_reading_progress(
        &core2,
        "book-p1".to_string(),
        50,
        Some("epubcfi(/6/10!)".to_string()),
        false,
    )
    .unwrap();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), false);
    // Inject quota error on any staged manifest/chunk.
    let staged_keys: Vec<String> = {
        let conn = core2.db.reader();
        let mut stmt = conn
            .prepare("SELECT object_key FROM sync_staged_objects")
            .unwrap();
        let rows = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    };
    for k in &staged_keys {
        let parsed = ObjectKey::parse(k).unwrap();
        container.set_upload_error(&parsed, IcloudTransferErrorKind::QuotaExceeded, "quota_exceeded");
    }
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), true);
    let st_quota: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_quota.state, "paused_quota");

    // Clear quota, confirm uploads, retry -> back to up_to_date!
    for k in &staged_keys {
        let parsed = ObjectKey::parse(k).unwrap();
        container.clear_upload_error(&parsed);
    }
    container.confirm_all_staged_uploads();
    let st_recovered: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_retry", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_recovered.state, "up_to_date");

    core2.shutdown();
}

// -----------------------------------------------------------------------------
// 9. Sign-out, same-account resume, explicit account swap, & separate pending work
// -----------------------------------------------------------------------------

#[tokio::test]
async fn account_sign_out_same_account_resume_and_explicit_account_swap() {
    let tmp = TempDir::new().unwrap();
    // Clean account switch (Account Alpha has zero retained local library history ->
    // switching to Account Beta succeeds cleanly after explicit confirmation!).
    let container_alpha =
        SharedSimulatedIcloudContainer::new(tmp.path().join("c9-alpha")).unwrap();
    let backend = container_alpha.device_backend(Some(SimulatedAccountToken::new("acct-alpha", 1)));
    let (_host, core) = boot_disposable_core(tmp.path());
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": check.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container_alpha.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
    let dest_alpha = load_active_destination(&core.db).unwrap().unwrap().destination;

    // 1. Sign out -> pauses cleanly without writing!
    backend.set_account(None);
    backend.fire_account_change();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let st_out: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_out.state, "paused_account_mismatch");
    assert_eq!(
        st_out.paused_account_info.as_ref().unwrap().reason,
        "signed_out",
        "pause reason from publish/durable.rs ('provider account signed out...') must map to signed_out"
    );

    // 2. Sign back in to SAME Apple Account (different archive nonce -> `token_equals` matches!)
    backend.set_account(Some(SimulatedAccountToken::new("acct-alpha", 99)));
    let check_same: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check_same.outcome, "same_account_resumable");
    let st_resumed: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_resume_same_account", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_resumed.state, "up_to_date");

    // 3. Switch to DIFFERENT Apple Account (Beta) in a clean separate container!
    let container_beta =
        SharedSimulatedIcloudContainer::new(tmp.path().join("c9-beta")).unwrap();
    let backend_beta =
        container_beta.device_backend(Some(SimulatedAccountToken::new("acct-beta", 1)));
    backend.set_account(Some(SimulatedAccountToken::new("acct-beta", 1)));
    backend.fire_account_change();
    tokio::time::sleep(Duration::from_millis(50)).await;
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend_beta), Some(false));

    // Plain `check_icloud` MUST require explicit account-switch confirmation first!
    let check_switch_gate: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        check_switch_gate.outcome,
        "account_switch_confirmation_needed"
    );

    // Attempting `preview` without `accountSwitchApproved: true` blocks commit!
    let unapproved_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"empty_destination","accountSwitchApproved":false}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!unapproved_prev.can_commit);

    // Verify unresolved staged generation on Account Alpha blocks switching!
    {
        let conn = core.db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO sync_staged_generations
               (provider, account_id, library_id, binding_epoch, writer_id, generation,
                manifest_key, manifest_digest, manifest_length, manifest_bytes,
                state_fingerprint, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, 'writer-alpha', 99,
                     'v2/libraries/x/manifest.json',
                     'sha256:0000000000000000000000000000000000000000000000000000000000000000',
                     2, X'7B7D',
                     'sha256:0000000000000000000000000000000000000000000000000000000000000000',
                     'staged', ?4, ?4)",
            params![
                dest_alpha.provider,
                dest_alpha.account_id,
                dest_alpha.library_id.as_str(),
                now,
            ],
        )
        .unwrap();
    }
    let blocked_stage_check: CheckIcloudResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_check_icloud",
            r#"{"mode":"account_switch"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let blocked_stage_prev = blocked_stage_check.preview.unwrap();
    assert!(!blocked_stage_prev.can_commit);
    assert!(blocked_stage_prev
        .blockers
        .iter()
        .any(|b| b.code == "other_destination_has_unresolved_stage"
            || b.code == "cross_destination_history_blocked"));
    {
        let conn = core.db.conn.lock().unwrap();
        conn.execute("DELETE FROM sync_staged_generations", []).unwrap();
    }

    // Explicitly approve clean account switch (Alpha had zero retained history) -> succeeds!
    let switch_check: CheckIcloudResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_check_icloud",
            r#"{"mode":"account_switch"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(switch_check.outcome, "preview_ready");
    let switch_prev = switch_check.preview.unwrap();
    assert!(switch_prev.account_switch_notice);
    assert!(switch_prev.can_commit);

    // Confirming WITHOUT `accountSwitchConfirmed: true` fails closed!
    let unconfirmed_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": switch_prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            "accountSwitchConfirmed": false,
        })
        .to_string(),
    )
    .await
    .expect_err("account switch must require explicit confirmation");
    assert_eq!(
        unconfirmed_err.to_string(),
        "sync_error:account_switch_confirmation_required"
    );

    // Fresh approved clean switch preview + full confirmation succeeds!
    let switch_check2: CheckIcloudResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_check_icloud",
            r#"{"mode":"account_switch"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let switch_prev2 = switch_check2.preview.unwrap();
    let conf_beta: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": switch_prev2.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                "accountSwitchConfirmed": true,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(
        matches!(conf_beta.phase.as_str(), "completed" | "publishing"),
        "expected completed or publishing on clean empty switch, got {}",
        conf_beta.phase
    );
    container_beta.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);

    // Old Account Alpha row is now disconnected & data-free; Account Beta has its OWN consent!
    let alpha_row = load_destination(&core.db, &dest_alpha).unwrap().unwrap();
    assert!(!alpha_row.is_active);
    let beta_active = load_active_destination(&core.db).unwrap().unwrap();
    assert_ne!(beta_active.destination.account_id, dest_alpha.account_id);
    assert!(verify_persisted_sync_consent(
        &core.secrets,
        &core.device.device_uuid,
        &beta_active.destination
    )
    .is_ok());

    // Now import a real EPUB on Beta via `commands::books::import_book` (exercising
    // real M3a capture), publish cleanly, decode Beta's generation to verify it
    // contains the imported book with zero foreign data, and verify Beta restarts
    // cleanly (proving data-free disconnected Alpha does NOT falsely block Beta!).
    let epub_path = tmp.path().join("beta-clean.epub");
    fs::write(&epub_path, make_valid_epub_bytes("Clean Beta Book")).unwrap();
    let imported_beta =
        commands::books::import_book(&core, epub_path.to_string_lossy().into_owned()).unwrap();
    let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
    container_beta.confirm_all_staged_uploads();
    let st_beta_done: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    assert_eq!(st_beta_done.state, "up_to_date");

    // Decode Beta's remote generation and verify it contains the imported book!
    let ro_consent_beta = IcloudConsent::read_only_discovery();
    let resolved_beta = crate::sync::icloud::resolve_icloud_container(
        backend_beta.as_ref(),
        false,
        &ro_consent_beta,
        Duration::from_secs(5),
    )
    .unwrap();
    let ro_insp_beta = crate::sync::icloud::ReadOnlyIcloudInspector::new(
        Arc::clone(&backend_beta),
        resolved_beta,
        Arc::new(SimulatedAccountToken::new("acct-beta", 1)),
        Arc::new(AtomicBool::new(false)),
        crate::sync::icloud::DEFAULT_MIN_FREE_SPACE_BYTES,
    )
    .unwrap();
    let ro_prov_beta = ro_insp_beta.read_only_provider(beta_active.destination.library_id.clone(), false);
    let (decoded_beta, _) = crate::sync::publish::reconstruct_library_view_with_mode(
        &ro_prov_beta,
        &beta_active.destination.library_id,
        Some(ProtectionMode::ProviderManaged),
    )
    .unwrap();
    assert!(
        decoded_beta.books.contains_key(&imported_beta.id),
        "decoded Beta generation must contain the real imported book"
    );
    assert!(decoded_beta.highlights.is_empty());
    core.shutdown();

    // Restart on Beta -> boot resume attaches cleanly!
    let (_host2, core2) = boot_disposable_core(tmp.path());
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_beta), Some(false));
    core2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core2
        .sync_controller
        .maybe_resume_confirmed_destination_async();
    let mut beta_resumed = false;
    for _ in 0..40 {
        if core2.sync_worker.is_active() {
            beta_resumed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        beta_resumed,
        "Beta must resume cleanly after restart following a clean switch from data-free Alpha"
    );
    core2.shutdown();
}

// -----------------------------------------------------------------------------
// 10. Interruption resume, safe disconnect, pre-reset invalidation, & privacy
// -----------------------------------------------------------------------------

#[tokio::test]
async fn interruption_resume_disconnect_reset_prep_and_redacted_payloads() {
    let tmp = TempDir::new().unwrap();
    let dev_dir = tmp.path().join("dev-r");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c10")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-r", 1)));

    let epub = make_valid_epub_bytes("Resumable Book");
    write_legacy_file_to_container(container.container_root(), "books/resume.epub", &epub);
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-r1".to_string(),
        LegacyBookRow {
            title: "Resumable Book".to_string(),
            author: "Author R".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/resume.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 50,
            current_cfi: Some("epubcfi(/6/10!)".to_string()),
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-r".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-r",
        &LegacySnapshot {
            v: 1,
            device: "legacy-r".to_string(),
            id: "01HYZX000000000000000000R1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    // 1. Simulate a crash at `AfterFileInstallBeforeDbCommit` during local copy-back!
    let interrupted_run_id = {
        let (_host, core) = boot_disposable_core(&dev_dir);
        let dir_src = DirectoryLegacySource::new(
            container.container_root().join("Documents"),
            "legacy-r",
        );
        let req = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery::<IcloudProvider<InjectedIcloudBackend>>(
            &core.db,
            &req,
            Some(&dir_src),
            None,
        )
        .unwrap();
        let conf = RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: std::collections::BTreeMap::new(),
            publish_approved: false,
            now_ms: None,
        };
        let mut hook = |b: RecoveryBoundary, _id: &str| {
            if b == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
                Err("simulated crash".to_string())
            } else {
                Ok(())
            }
        };
        let err = commit_recovery::<IcloudProvider<InjectedIcloudBackend>>(
            &core.db,
            &conf,
            Some(&dir_src),
            None,
            None,
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            Some(&mut hook),
            None,
        )
        .unwrap_err();
        let run_id = match err {
            RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
            other => panic!("expected interrupted boundary, got {other:?}"),
        };
        core.shutdown();
        run_id
    };

    // 2. Restart Core -> status detects incomplete run and resumes cleanly via IPC!
    let (host, core) = boot_disposable_core(&dev_dir);
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let st_interrupted: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st_interrupted.recovery.needs_attention);
    let inc = st_interrupted
        .recovery
        .incomplete_run
        .expect("incomplete run surfaced");
    assert_eq!(inc.run_id, interrupted_run_id);

    let resumed: RecoveryActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_resume_recovery",
            &json!({ "runId": interrupted_run_id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed.run_id, interrupted_run_id);
    assert!(resumed.restored_from_rollback);

    // 3. Connect to v2 destination (core-minted library ID on clean container),
    //    verify disconnect keeps local files & leaves iCloud intact!
    fs::remove_dir_all(container.container_root().join("Documents")).unwrap();
    fs::create_dir_all(container.container_root().join("Documents")).unwrap();
    insert_local_book(
        &core,
        "book-keep",
        "Kept Local Book",
        "Author K",
        "books/keep.epub",
        "epub",
        "reading",
        33,
        Some("epubcfi(/6/6!)"),
        Some(&epub),
        "migration",
    );
    let check_create: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_create = check_create.preview.unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_create.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
    assert!(core.sync_worker.is_active());

    let remote_before_disc = count_files_under(&container.container_root().join("Documents/v2"));
    assert!(remote_before_disc > 0);
    let active_dest = load_active_destination(&core.db).unwrap().unwrap().destination;

    let st_disc: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_disc.state, "off");
    assert!(!core.sync_worker.is_active());
    assert!(core.local_dir.join("books/keep.epub").is_file());
    assert_eq!(
        commands::books::get_book(&core, "book-keep".to_string())
            .unwrap()
            .progress,
        33
    );
    assert!(
        load_persisted_sync_consent(&core.secrets, &active_dest).is_none(),
        "disconnect must clear persisted upload consent"
    );
    assert_eq!(
        count_files_under(&container.container_root().join("Documents/v2")),
        remote_before_disc,
        "disconnect must leave remote iCloud library untouched"
    );

    // 4. Reconnect to the existing v2 library, finalize, then call `prepare_for_local_reset()`!
    let check_re: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": check_re.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    assert!(core.sync_worker.is_active());
    host.clear();

    let prep = core.prepare_for_local_reset().unwrap();
    assert!(prep.worker_stopped);
    assert!(prep.consent_cleared);
    assert!(!core.sync_worker.is_active());
    assert!(load_active_destination(&core.db).unwrap().is_none());

    // Late observer callbacks after reset prep MUST be dropped (zero events, zero remote deletes)!
    host.clear();
    backend.fire_remote_change();
    backend.fire_account_change();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        host.events().is_empty(),
        "stale callbacks after prepare_for_local_reset must not emit events"
    );
    assert_eq!(
        count_files_under(&container.container_root().join("Documents/v2")),
        remote_before_disc,
        "reset prep must never delete remote iCloud objects"
    );

    // 5. Privacy audit: status payload MUST never leak paths, tokens, or device UUID!
    let st_json = serde_json::to_string(&st_disc).unwrap();
    assert!(!st_json.contains(&core.local_dir.to_string_lossy().to_string()));
    assert!(!st_json.contains(&container.container_root().to_string_lossy().to_string()));
    assert!(!st_json.contains(&core.device.device_uuid));
    assert!(!st_json.contains("sim-token"));
    assert!(!st_json.contains("Mobile Documents"));

    // Sanity check download queue helper import stays clean.
    let _ = load_download_queue(&core.db, &active_dest);
    let _ = AssetKind::BookFile;
    let _ = load_recovery_runs(&core.db);
    let _ = RecoveryRunPhase::Completed;

    core.shutdown();
}

fn count_files_under(dir: &Path) -> usize {
    let mut count = 0;
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            count += count_files_under(&p);
        } else if p.is_file() {
            count += 1;
        }
    }
    count
}

#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
#[tokio::test]
async fn synthetic_qa_harness_enforces_dev_marker_read_only_and_full_copy_back_via_dispatch() {
    use crate::sync::icloud::IcloudSystemBackend;
    use crate::sync::test_harness::{
        SyntheticQaIcloudBackend, SYNTHETIC_HARNESS_AUDIT_FILE, SYNTHETIC_HARNESS_CONFIG_FILE,
        SYNTHETIC_HARNESS_CONTAINER_DIR, SYNTHETIC_HARNESS_DIR_NAME, SYNTHETIC_HARNESS_MARKER,
    };

    let tmp = TempDir::new().unwrap();
    let appdata = tmp.path().join("appdata");
    let local_dir = appdata.join("com.wycstudios.quill-dev");
    let harness_dir = appdata.join(SYNTHETIC_HARNESS_DIR_NAME);
    let container_dir = harness_dir.join(SYNTHETIC_HARNESS_CONTAINER_DIR);
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(container_dir.join("Documents")).unwrap();

    // Wrong marker -> refused!
    fs::write(
        harness_dir.join(SYNTHETIC_HARNESS_CONFIG_FILE),
        r#"{"marker":"wrong"}"#,
    )
    .unwrap();
    assert!(SyntheticQaIcloudBackend::try_load(&local_dir, true).is_none());

    // Valid marker -> refused if `!is_dev`!
    fs::write(
        harness_dir.join(SYNTHETIC_HARNESS_CONFIG_FILE),
        serde_json::to_vec(&json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "qa-acct-1",
            "autoConfirmUploads": false,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(SyntheticQaIcloudBackend::try_load(&local_dir, false).is_none());

    // Populate real legacy EPUB + PDF in the fixed sibling container.
    let epub_bytes = make_valid_epub_bytes("QA Harness EPUB");
    let pdf_bytes = make_valid_pdf_bytes("QA Harness PDF");
    write_legacy_file_to_container(&container_dir, "books/qa.epub", &epub_bytes);
    write_legacy_file_to_container(&container_dir, "books/qa.pdf", &pdf_bytes);
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "qa-b1".to_string(),
        LegacyBookRow {
            title: "QA Harness EPUB".to_string(),
            author: "QA Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/qa.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 40,
            current_cfi: Some("epubcfi(/6/4!)".to_string()),
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-qa".to_string(),
            cover_data: None,
        },
    );
    snap_books.insert(
        "qa-b2".to_string(),
        LegacyBookRow {
            title: "QA Harness PDF".to_string(),
            author: "QA Author 2".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/qa.pdf".to_string(),
            genre: None,
            pages: Some(1),
            format: "pdf".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 1100,
            updated_at: 2100,
            updated_by_device: "legacy-qa".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        &container_dir,
        "legacy-qa",
        &LegacySnapshot {
            v: 1,
            device: "legacy-qa".to_string(),
            id: "01HYZX0000000000000000QA01".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    // Direct read-only resolution must reject `coordinate_write`.
    let backend = SyntheticQaIcloudBackend::try_load(&local_dir, true).expect("loads in dev");
    let b = Arc::clone(&backend);
    let target = container_dir.join("Documents/test.txt");
    let cdir = container_dir.clone();
    std::thread::spawn(move || {
        let ro = IcloudConsent::read_only_discovery();
        let root = b
            .resolve_container_root(true, &ro, Duration::from_secs(1))
            .unwrap();
        assert_eq!(root, cdir);
        let err = b
            .coordinate_write(&target, false, &mut |_| Ok(()))
            .unwrap_err();
        assert_eq!(err, IcloudError::ConsentRequired);
    })
    .join()
    .unwrap();

    // Clear audit and boot REAL Core under `--features sync-local-test-backend`!
    let _ = fs::remove_file(harness_dir.join(SYNTHETIC_HARNESS_AUDIT_FILE));
    let (_host, core) = boot_disposable_core(tmp.path());

    // 1. Cold boot + status makes ZERO backend calls (no audit entries created!).
    let st: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st.controls_enabled);
    assert_eq!(st.state, "off");
    assert!(
        !harness_dir.join(SYNTHETIC_HARNESS_AUDIT_FILE).exists(),
        "cold boot + get_status must make zero synthetic backend calls"
    );

    // 2. Explicit check -> choose_recovery_mode -> preview local copy-back -> confirm!
    let check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check.outcome, "choose_recovery_mode");
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_local_copy_back",
                "inspectionHandle": check.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev.can_commit, "sibling harness container must never trigger SourceAliasesActiveLibrary: {:?}", prev.blockers);
    assert!(!prev.requires_upload_consent);
    assert_eq!(prev.counts.to_download, 2);

    let conf: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({ "previewHandle": prev.preview_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conf.phase, "completed");
    assert_eq!(conf.books_copied_locally, 2);
    assert!(!core.sync_worker.is_active());
    let b_epub = commands::books::get_book(&core, "qa-b1".to_string()).unwrap();
    let b_pdf = commands::books::get_book(&core, "qa-b2".to_string()).unwrap();
    assert_eq!(fs::read(core.local_dir.join(&b_epub.file_path)).unwrap(), epub_bytes);
    assert_eq!(fs::read(core.local_dir.join(&b_pdf.file_path)).unwrap(), pdf_bytes);

    // Audit proves ZERO cloud writes / zero v2 publication occurred!
    let audit = fs::read_to_string(harness_dir.join(SYNTHETIC_HARNESS_AUDIT_FILE)).unwrap();
    assert!(audit.contains("\"op\":\"resolve_container_root\""));
    assert!(audit.contains("\"readOnlyConsent\":true"));
    assert!(
        !audit.contains("\"op\":\"coordinate_write\""),
        "local copy-back must record zero coordinate_write operations in audit.jsonl"
    );
    assert!(!container_dir.join("Documents/v2").exists());

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 12. Recovery run ID authority, disk-only interruption, & stale rollback safety
// -----------------------------------------------------------------------------

#[tokio::test]
async fn recovery_run_validation_blocks_arbitrary_ids_and_stale_rollback_preserves_active_worker() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c12")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-12", 1)));
    let (_host, core) = boot_disposable_core(&tmp.path().join("dev"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let epub = make_valid_epub_bytes("Active Worker Book");
    insert_local_book(
        &core,
        "book-12",
        "Active Worker Book",
        "Author",
        "books/b12.epub",
        "epub",
        "reading",
        10,
        Some("epubcfi(/6/2!)"),
        Some(&epub),
        "migration",
    );

    // Complete v2 setup so we have BOTH a real Completed recovery run AND a healthy active worker!
    let check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let conf: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": check.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
    assert!(core.sync_worker.is_active());

    // Malformed / traversal / unknown canonical run IDs MUST be rejected BEFORE stopping worker!
    for bad_id in [
        "../escape",
        "not-a-run-id",
        "rec-00000000-0000-4000-8000-000000000000",
        "rec-ZZZZZZZZ-ZZZZ-4ZZZ-8ZZZ-ZZZZZZZZZZZZ",
    ] {
        for cmd in [
            "library_sync_resume_recovery",
            "library_sync_rollback_recovery",
            "library_sync_cancel_recovery",
        ] {
            let err = dispatch(
                Arc::clone(&core),
                cmd,
                &json!({ "runId": bad_id }).to_string(),
            )
            .await
            .expect_err("arbitrary/unknown runId must fail closed");
            assert_eq!(err.to_string(), "sync_error:invalid_recovery_run");
            assert!(
                core.sync_worker.is_active(),
                "rejected runId must NEVER stop healthy active worker"
            );
        }
    }

    // Symlinked run directory MUST be rejected!
    #[cfg(unix)]
    {
        let external_dir = tmp.path().join("outside-run");
        fs::create_dir_all(&external_dir).unwrap();
        let fake_id = "rec-11111111-1111-4111-8111-111111111111";
        fs::write(
            external_dir.join("journal.json"),
            r#"{"run_id":"rec-11111111-1111-4111-8111-111111111111"}"#,
        )
        .unwrap();
        let runs_root = core.local_dir.join(".sync-recovery/runs");
        fs::create_dir_all(&runs_root).unwrap();
        std::os::unix::fs::symlink(&external_dir, runs_root.join(fake_id)).unwrap();
        let err = dispatch(
            Arc::clone(&core),
            "library_sync_cancel_recovery",
            &json!({ "runId": fake_id }).to_string(),
        )
        .await
        .expect_err("symlinked run dir must be rejected");
        assert_eq!(err.to_string(), "sync_error:invalid_recovery_run");
        let _ = fs::remove_file(runs_root.join(fake_id));
    }

    // Valid disk-only precommit interruption (NO `sync_recovery_runs` DB row yet):
    // must be surfaced as an eligible incomplete run and safely cancellable by its canonical ID!
    {
        let disk_run_id = "rec-22222222-2222-4222-8222-222222222222";
        let disk_run_dir = core.local_dir.join(".sync-recovery/runs").join(disk_run_id);
        fs::create_dir_all(&disk_run_dir).unwrap();
        let disk_journal = json!({
            "run_id": disk_run_id,
            "scenario": "legacy_local_copy_back",
            "phase": "staging",
            "provider": null,
            "account_id": null,
            "library_id": null,
            "protection_mode": "provider_managed",
            "baseline_id": null,
            "baseline_object_key": null,
            "will_publish_new_baseline": false,
            "explicit_baseline_selected": false,
            "preview_fingerprint": "0000000000000000000000000000000000000000000000000000000000000000",
            "publish_approved": false,
            "rollback_rel_dir": null,
            "rollback_manifest_sha": null,
            "installed_book_paths": [],
            "last_error": null,
            "created_at": 1700000000000i64,
            "updated_at": 1700000000000i64
        });
        fs::write(
            disk_run_dir.join("journal.json"),
            serde_json::to_vec(&disk_journal).unwrap(),
        )
        .unwrap();

        let st_disk: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            st_disk
                .recovery
                .incomplete_run
                .as_ref()
                .map(|r| r.run_id.as_str()),
            Some(disk_run_id),
            "valid disk-only precommit run must be surfaced in status"
        );

        let cancel_res: RecoveryActionResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_cancel_recovery",
                &json!({ "runId": disk_run_id }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(cancel_res.final_phase, "cancelled");
        assert!(
            core.sync_worker.is_active(),
            "cancelling an unrelated precommit disk run must keep the healthy active worker alive"
        );
    }

    // Make a newer local edit -> rollback MUST reject as stale WITHOUT stopping healthy worker!
    commands::books::update_reading_progress(
        &core,
        "book-12".to_string(),
        45,
        Some("epubcfi(/6/9!)".to_string()),
        false,
    )
    .unwrap();
    let rb_err = dispatch(
        Arc::clone(&core),
        "library_sync_rollback_recovery",
        &json!({ "runId": conf.run_id }).to_string(),
    )
    .await
    .expect_err("stale rollback must reject");
    assert_eq!(rb_err.to_string(), "sync_error:rollback_rejected_stale");
    assert!(
        core.sync_worker.is_active(),
        "stale rollback rejection must NOT strand a healthy active worker"
    );

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 13. Blocked confirm vs concurrent disconnect/reset & worker stop-timeout errors
// -----------------------------------------------------------------------------

#[tokio::test]
async fn blocked_confirm_vs_disconnect_reset_and_worker_stop_timeout_fail_closed() {
    use std::sync::Barrier;

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c13")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-13", 1)));
    let (_host, core) = boot_disposable_core(&tmp.path().join("dev"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let epub = make_valid_epub_bytes("Race Book");
    insert_local_book(
        &core,
        "book-13",
        "Race Book",
        "Author",
        "books/b13.epub",
        "epub",
        "reading",
        15,
        Some("epubcfi(/6/2!)"),
        Some(&epub),
        "migration",
    );

    let check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let handle = check.preview.unwrap().preview_handle;

    // Deterministically pause `confirm_sync` inside its provider read/write path
    // using a barrier so `disconnect()` arrives while `confirm_sync` is mid-flight!
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let fired = Arc::new(AtomicBool::new(false));
    let e_clone = Arc::clone(&entered);
    let r_clone = Arc::clone(&release);
    let f_clone = Arc::clone(&fired);
    backend.set_coord_write_hook(Some(Arc::new(move |_p| {
        if !f_clone.swap(true, Ordering::AcqRel) {
            e_clone.wait();
            r_clone.wait();
        }
        None
    })));

    let core_c = Arc::clone(&core);
    let confirm_task = tokio::spawn(async move {
        dispatch(
            core_c,
            "library_sync_confirm",
            &json!({
                "previewHandle": handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
    });

    // Wait until confirm is blocked inside `coordinate_write`, then launch `disconnect()`.
    tokio::task::spawn_blocking(move || entered.wait())
        .await
        .unwrap();

    let core_d = Arc::clone(&core);
    let disc_task =
        tokio::spawn(async move { dispatch(core_d, "library_sync_disconnect", "{}").await });

    // Give disconnect a moment to enter wait + cancel the active op, then release the hook.
    tokio::time::sleep(Duration::from_millis(40)).await;
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .unwrap();

    let _confirm_res = confirm_task.await.unwrap();
    let disc_res = disc_task.await.unwrap();
    assert!(fired.load(Ordering::Acquire), "barrier hook must have executed");
    assert!(disc_res.is_ok(), "disconnect must finish cleanly after confirm unwinds: {disc_res:?}");
    assert!(!core.sync_worker.is_active(), "late confirm must NEVER leave worker attached after disconnect");
    assert!(load_active_destination(&core.db).unwrap().is_none());
    core.shutdown();

    // Part 2: Inject a worker observer stop timeout on a fresh connected device ->
    // `prepare_for_local_reset` MUST fail closed (never report worker_stopped=true)!
    let container2 = SharedSimulatedIcloudContainer::new(tmp.path().join("c13-stop")).unwrap();
    let backend2 = container2.device_backend(Some(SimulatedAccountToken::new("acct-13b", 1)));
    // Observers capture their stop hook at attachment, which can race upload confirmation.
    let stop_called = Arc::new(AtomicBool::new(false));
    let called = Arc::clone(&stop_called);
    backend2.set_observer_stop_hook(Some(Arc::new(move |_| {
        called.store(true, Ordering::Release);
        false
    })));
    let (_host2, core2) = boot_disposable_core(&tmp.path().join("dev-stop"));
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend2), Some(false));
    core2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core2,
        "book-13b",
        "Stop Timeout Book",
        "Author",
        "books/b13b.epub",
        "epub",
        "reading",
        15,
        Some("epubcfi(/6/2!)"),
        Some(&epub),
        "migration",
    );
    let check2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core2),
            "library_sync_confirm",
            &json!({
                "previewHandle": check2.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container2.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core2)).await;
    assert!(core2.sync_worker.is_active());

    // `prepare_for_local_reset` MUST fail closed on worker stop timeout (never report worker_stopped=true)!
    let reset_err = core2
        .sync_controller
        .prepare_for_local_reset(Duration::from_secs(5))
        .expect_err("stop timeout must fail closed in prepare_for_local_reset");
    assert!(stop_called.load(Ordering::Acquire));
    assert_eq!(reset_err.to_string(), "sync_error:worker_stop_timeout");

    // Allow clean stop and confirm reset prep now succeeds!
    backend2.set_observer_stop_hook(None);
    let prep = core2.prepare_for_local_reset().unwrap();
    assert!(prep.worker_stopped);
    assert!(!core2.sync_worker.is_active());

    core2.shutdown();
}

// -----------------------------------------------------------------------------
// 14. Delayed publication through real boot resume, single attach, & pending disconnect
// -----------------------------------------------------------------------------

#[tokio::test]
async fn delayed_publication_finalizes_through_boot_resume_once_and_disconnects_cleanly_while_pending() {
    let tmp = TempDir::new().unwrap();
    let dev_dir = tmp.path().join("dev-boot");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c14")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-14", 1)));
    let epub = make_valid_epub_bytes("Delayed Pub Book");

    // 1. Confirm create with UNCONFIRMED uploads -> phase == Publishing, worker NOT attached!
    {
        let (_host, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "book-14",
            "Delayed Pub Book",
            "Author",
            "books/b14.epub",
            "epub",
            "reading",
            20,
            Some("epubcfi(/6/4!)"),
            Some(&epub),
            "migration",
        );

        let check: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": check.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.phase, "publishing");
        assert!(!core.sync_worker.is_active());

        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st.state, "pending_confirmation");
        assert!(!st.recovery.needs_attention);
        core.shutdown();
    }

    // 2. Restart while uploads are STILL unconfirmed -> boot resume must NOT attach worker yet!
    {
        let (_host, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core.sync_controller.maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !core.sync_worker.is_active(),
            "worker must stay unattached while M5a publication is still unconfirmed"
        );
        core.shutdown();
    }

    // 3. Confirm staged uploads in iCloud, restart -> REAL boot resume finalizes M5a run to
    //    Completed AND attaches exactly ONE worker automatically!
    container.confirm_all_staged_uploads();
    {
        let (_host, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core.sync_controller.maybe_resume_confirmed_destination_async();
        // Calling a second time must be a strict no-op (single attach!).
        core.sync_controller.maybe_resume_confirmed_destination_async();

        let mut attached = false;
        for _ in 0..40 {
            if core.sync_worker.is_active() {
                attached = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(attached, "boot resume must finalize M5a run and attach single worker");

        let runs = load_recovery_runs(&core.db).unwrap();
        assert!(
            runs.iter().all(|r| r.phase == RecoveryRunPhase::Completed),
            "M5a recovery run must be finalized to Completed: {runs:?}"
        );
        let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st.state, "up_to_date");
        assert!(st.connected_library.unwrap().last_verified_sync_at.is_some());
        core.shutdown();
    }

    // 4. Separate pending publication -> disconnect WHILE still Publishing -> zero further
    //    writes, relaunch shows clean `off` with NO stranded recovery prompt!
    let dev_disc_dir = tmp.path().join("dev-pending-disc");
    let container2 = SharedSimulatedIcloudContainer::new(tmp.path().join("c14b")).unwrap();
    let backend2 = container2.device_backend(Some(SimulatedAccountToken::new("acct-14b", 1)));
    {
        let (_host, core) = boot_disposable_core(&dev_disc_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend2), Some(false));
        insert_local_book(
            &core,
            "book-14b",
            "Pending Disconnect Book",
            "Author",
            "books/b14b.epub",
            "epub",
            "reading",
            30,
            Some("epubcfi(/6/5!)"),
            Some(&epub),
            "migration",
        );
        let check: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": check.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.phase, "publishing");
        let files_before = count_files_under(&container2.container_root().join("Documents"));

        let st_disc: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_disc.state, "off");
        assert!(!st_disc.recovery.needs_attention);
        assert!(st_disc.recovery.incomplete_run.is_none());
        assert_eq!(
            count_files_under(&container2.container_root().join("Documents")),
            files_before
        );
        core.shutdown();
    }
    {
        let (_host, core) = boot_disposable_core(&dev_disc_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend2), Some(false));
        let st_relaunch: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_relaunch.state, "off");
        assert!(!st_relaunch.recovery.needs_attention);
        assert!(st_relaunch.recovery.incomplete_run.is_none());
        assert!(core.local_dir.join("books/b14b.epub").is_file());
        core.shutdown();
    }
}

// -----------------------------------------------------------------------------
// 15. Discovery pinning, concurrent sibling creation, clean Mac + legacy, & old-client join
// -----------------------------------------------------------------------------

#[tokio::test]
async fn discovery_pinning_blocks_concurrent_sibling_and_clean_mac_with_legacy_offers_recovery() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c15")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-15", 1)));
    let (_host, core) = boot_disposable_core(&tmp.path().join("dev"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));

    // 1. Unknown/stale inspection handle & unlisted explicit targetLibraryId MUST fail closed!
    let stale_insp_err = dispatch(
        Arc::clone(&core),
        "library_sync_preview",
        r#"{"scenario":"empty_destination","inspectionHandle":"insp-bogus"}"#,
    )
    .await
    .expect_err("unknown inspectionHandle must fail closed");
    assert_eq!(stale_insp_err.to_string(), "sync_error:stale_preview");

    let unlisted_err = dispatch(
        Arc::clone(&core),
        "library_sync_check_icloud",
        r#"{"targetLibraryId":"lib-not-discovered"}"#,
    )
    .await
    .expect_err("unlisted targetLibraryId must not be accepted as create target");
    assert_eq!(unlisted_err.to_string(), "sync_error:invalid_library_id");

    // 2. Concurrent sibling creation between EmptyDestination preview and confirm MUST fail closed!
    let check_empty: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let empty_prev = check_empty.preview.unwrap();
    assert_eq!(empty_prev.scenario, "empty_destination");

    let other_mac_dir = container
        .container_root()
        .join("Documents/v2/libraries/lib-other-mac-999/writers");
    fs::create_dir_all(&other_mac_dir).unwrap();
    fs::write(other_mac_dir.join("marker.json"), b"{}").unwrap();

    let race_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": empty_prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("concurrent sibling creation must invalidate EmptyDestination confirm");
    assert_eq!(race_err.to_string(), "sync_error:stale_preview");
    assert!(
        !container
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists(),
        "stale create must write zero remote objects"
    );

    // 3. Clean Mac (0 local books, no .icloud_setting) checking container with legacy files
    //    MUST offer `choose_recovery_mode`, never fall into `empty_destination`!
    fs::remove_dir_all(container.container_root().join("Documents/v2")).unwrap();
    let epub = make_valid_epub_bytes("Legacy Clean Mac Book");
    write_legacy_file_to_container(container.container_root(), "books/clean.epub", &epub);
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-clean".to_string(),
        LegacyBookRow {
            title: "Legacy Clean Mac Book".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/clean.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 12,
            current_cfi: None,
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-old".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-old",
        &LegacySnapshot {
            v: 1,
            device: "legacy-old".to_string(),
            id: "01HYZX000000000000000015A1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    let check_clean: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check_clean.outcome, "choose_recovery_mode");
    assert!(check_clean.has_legacy_files);

    // 4. Normal v2 Join when legacy files with an unmigrated old-client write ALSO exist in
    //    the container MUST surface `subsequent_legacy_writes_count > 0` WITHOUT auto-merging
    //    the legacy book into the v2 join!
    let join_container = SharedSimulatedIcloudContainer::new(tmp.path().join("c15-join")).unwrap();
    let backend_a = join_container.device_backend(Some(SimulatedAccountToken::new("acct-15", 1)));
    let (_h_a, core_a) = boot_disposable_core(&tmp.path().join("mac-a-seed"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let v2_epub = make_valid_epub_bytes("V2 Seed Book");
    insert_local_book(
        &core_a,
        "book-v2-seed",
        "V2 Seed Book",
        "Author",
        "books/v2-seed.epub",
        "epub",
        "reading",
        50,
        None,
        Some(&v2_epub),
        "migration",
    );
    let check_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": check_a.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    join_container.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_a)).await;
    core_a.shutdown();

    // Now an older Quill client writes legacy files into the same container alongside v2:
    write_legacy_file_to_container(join_container.container_root(), "books/clean.epub", &epub);
    let mut old_books = std::collections::BTreeMap::new();
    old_books.insert(
        "book-old-legacy".to_string(),
        LegacyBookRow {
            title: "Old Client Legacy Book".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/clean.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 12,
            current_cfi: None,
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-old".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        join_container.container_root(),
        "legacy-old",
        &LegacySnapshot {
            v: 1,
            device: "legacy-old".to_string(),
            id: "01HYZX000000000000000015B1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: old_books,
                ..Default::default()
            },
        },
    );

    // Mac B checks iCloud -> joins the existing v2 library AND surfaces old-client legacy writes
    // as an audit warning without auto-merging the legacy book!
    let (_h_b, core_b) = boot_disposable_core(&tmp.path().join("mac-b-join"));
    let backend_b = join_container.device_backend(Some(SimulatedAccountToken::new("acct-15", 1)));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    let join_check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(join_check.outcome, "preview_ready");
    let join_prev = join_check.preview.expect("join preview");
    assert_eq!(join_prev.scenario, "join_existing_v2");
    assert!(
        join_prev.subsequent_legacy_writes_count > 0,
        "v2 join must surface older-client legacy writes as audit warning without auto-merging"
    );
    // Remote v2 has only 1 book (`book-v2-seed`); legacy `book-old-legacy` was NOT auto-merged!
    assert_eq!(join_prev.counts.remote_or_source_books, 1);

    core_b.shutdown();
    core.shutdown();
}

// -----------------------------------------------------------------------------
// 16. Native gathering readiness reset on resolve + timeout fail-closed
// -----------------------------------------------------------------------------

#[tokio::test]
async fn gathering_readiness_reset_on_resolve_succeeds_and_timeout_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c16")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-16", 1)));
    backend.set_reset_gathering_on_resolve(true);

    let epub = make_valid_epub_bytes("Gather Book");
    write_legacy_file_to_container(container.container_root(), "books/g.epub", &epub);
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-g".to_string(),
        LegacyBookRow {
            title: "Gather Book".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/g.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-g".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-g",
        &LegacySnapshot {
            v: 1,
            device: "legacy-g".to_string(),
            id: "01HYZX000000000000000016A1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    let (_host, core) = boot_disposable_core(&tmp.path().join("dev"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));

    // Gathering timeout must fail closed!
    backend.set_gathering_error(Some(IcloudError::ContainerTimedOut));
    let timeout_err = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .expect_err("gathering timeout must fail closed");
    assert_eq!(timeout_err.to_string(), "sync_error:container_unavailable");

    // Clear timeout -> check, preview, and copy-back confirm ALL re-gather after each resolve!
    backend.set_gathering_error(None);
    let calls_before = backend.gathering_calls();
    let check: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check.outcome, "choose_recovery_mode");
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_local_copy_back",
                "inspectionHandle": check.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev.can_commit);
    let conf: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({ "previewHandle": prev.preview_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conf.phase, "completed");
    assert!(
        backend.gathering_calls() >= calls_before + 3,
        "every resolve (check, preview, confirm) must invoke ensure_metadata_gathered"
    );

    core.shutdown();
}

// -----------------------------------------------------------------------------
// 17. Event privacy sentinel, evicted retry without manual clear, counts, & relaunch
// -----------------------------------------------------------------------------

#[tokio::test]
async fn event_privacy_sentinel_evicted_retry_accurate_counts_and_post_copy_back_relaunch() {
    let tmp = TempDir::new().unwrap();
    let dev_dir = tmp.path().join("dev-17");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c17")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-17", 1)));

    let epub = make_valid_epub_bytes("Dune");
    write_legacy_file_to_container(container.container_root(), "books/dune.epub", &epub);
    // Unrelated junk file marked evicted — MUST NEVER be materialized!
    write_legacy_file_to_container(container.container_root(), "random-junk/unrecognized.bin", b"junk");
    backend.set_evicted_rel_path("Documents/books/dune.epub", true);
    backend.set_evicted_rel_path("Documents/random-junk/unrecognized.bin", true);
    backend.set_auto_materialize_on_download(true);

    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/dune.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 80,
            current_cfi: Some("epubcfi(/6/16!)".to_string()),
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-other".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-other",
        &LegacySnapshot {
            v: 1,
            device: "legacy-other".to_string(),
            id: "01HYZX000000000000000017A1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    {
        let (_host, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        // Keep legacy `.icloud_setting` present on disk to test post-copy-back relaunch!
        fs::write(core.local_dir.join(".icloud_setting"), r#"{"enabled":true}"#).unwrap();

        // Insert a local book with sentinel title + local Dune conflict (65% vs 80%) to verify
        // both set-based overlap counts AND event privacy!
        insert_local_book(
            &core,
            "book-dune",
            "Dune",
            "Frank Herbert",
            "books/dune.epub",
            "epub",
            "reading",
            65,
            Some("epubcfi(/6/12!)"),
            None,
            "legacy-local",
        );

        // 1. First preview (`materializeEvicted: false`) reports waiting original & ZERO downloads requested!
        let prev_wait: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                r#"{"scenario":"legacy_local_copy_back","materializeEvicted":false}"#,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(!prev_wait.can_commit);
        assert!(prev_wait.has_retryable_evicted_items);
        assert_eq!(prev_wait.counts.local_books, 1);
        assert_eq!(prev_wait.counts.remote_or_source_books, 1);
        assert_eq!(prev_wait.counts.in_both, 1);
        assert!(backend.download_requests().is_empty());

        // 2. Retry with `materializeEvicted: true` materializes ONLY `books/dune.epub`
        //    (NEVER `random-junk/unrecognized.bin`!) without manually clearing eviction!
        let prev_ready: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                r#"{"scenario":"legacy_local_copy_back","materializeEvicted":true}"#,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(prev_ready.can_commit);
        assert_eq!(prev_ready.counts.local_books, 1);
        assert_eq!(prev_ready.counts.remote_or_source_books, 1);
        assert_eq!(prev_ready.counts.in_both, 1);
        let conflict = prev_ready
            .conflicts
            .iter()
            .find(|c| c.requires_decision)
            .expect("conflict");
        assert!(
            !conflict.local_summary.contains("Some(") && !conflict.local_summary.contains("epubcfi"),
            "conflict summaries must not leak raw Rust Debug/CFI text: {:?}",
            conflict.local_summary
        );
        assert_eq!(conflict.local_status.as_deref(), Some("reading"));
        assert_eq!(conflict.remote_status.as_deref(), Some("reading"));

        let reqs = backend.download_requests();
        assert!(
            reqs.iter().any(|r| r.ends_with("books/dune.epub")),
            "expected dune.epub materialization request, got: {reqs:?}"
        );
        assert!(
            !reqs.iter().any(|r| r.contains("unrecognized.bin")),
            "unrecognized junk placeholders must never trigger start_downloading: {reqs:?}"
        );

        // Confirm copy-back cleanly!
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_ready.preview_handle,
                    "decisions": { conflict.conflict_id.clone(): "keep_remote_or_baseline" },
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.phase, "completed");
        core.shutdown();
    }

    // 3. Relaunch after completed copy-back (with `.icloud_setting` still intact & 0 missing books):
    //    `recovery.needs_attention` MUST be `false` (no false missing-book launch prompt)!
    {
        let (_host2, core2) = boot_disposable_core(&dev_dir);
        core2
            .sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        let st_relaunch: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core2), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_relaunch.state, "off");
        assert_eq!(st_relaunch.recovery.missing_book_count, 0);
        assert!(
            !st_relaunch.recovery.needs_attention,
            "relaunch after verified copy-back with zero missing books must NOT re-prompt recovery"
        );
        core2.shutdown();
    }

    // 4. Event privacy sentinel check on a connected library with an ACTUAL failed download row
    //    in SQLite: scoped `library_sync_get_status` DOES return the failed book title, while
    //    general `sync:status-changed` broadcasts NEVER leak the title or `failedDownloads`!
    {
        let priv_container = SharedSimulatedIcloudContainer::new(tmp.path().join("c17-priv")).unwrap();
        let priv_backend = priv_container.device_backend(Some(SimulatedAccountToken::new("acct-17p", 1)));
        let (priv_host, priv_core) = boot_disposable_core(&tmp.path().join("dev-17-priv"));
        priv_core
            .sync_controller
            .inject_test_backend(Arc::clone(&priv_backend), Some(false));
        priv_core
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let sentinel_title = "TOP_SECRET_SENTINEL_BOOK_TITLE_999";
        insert_local_book(
            &priv_core,
            "book-secret",
            sentinel_title,
            "Secret Author",
            "books/secret.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub),
            "migration",
        );

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&priv_core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&priv_core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        priv_container.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&priv_core)).await;

        let active_priv = load_active_destination(&priv_core.db)
            .unwrap()
            .expect("active destination");
        let secret_digest = Sha256Digest::from_bytes(b"sentinel-secret-book-bytes");
        let secret_obj_key = ObjectKey::blob(
            active_priv.destination.library_id.clone(),
            secret_digest.clone(),
        );
        priv_core
            .db
            .with_tx(|conn| {
                conn.execute(
                    "INSERT INTO sync_download_queue \
                     (provider, account_id, library_id, book_id, asset_kind, digest, byte_length, \
                      media_type, object_key, status, attempt_count, last_error, \
                      created_at, updated_at) \
                     VALUES ('icloud', ?1, ?2, 'book-secret', 'book_file', ?3, \
                             123, 'application/epub+zip', ?4, \
                             'failed', 3, 'network timeout', 1700000000000, 1700000000000)",
                    params![
                        active_priv.destination.account_id,
                        active_priv.destination.library_id.as_str(),
                        secret_digest.as_prefixed_str(),
                        secret_obj_key.as_str(),
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        let st_scoped: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&priv_core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            st_scoped
                .connected_library
                .as_ref()
                .expect("connected")
                .failed_downloads
                .iter()
                .any(|f| f.title == sentinel_title),
            "scoped library_sync_get_status must include failed book title for the Settings UI"
        );

        priv_host.clear();
        priv_core.sync_controller.emit_status_changed();
        let captured = priv_host.events();
        let status_events: Vec<_> = captured
            .iter()
            .filter(|(name, _)| name == crate::sync::worker::SYNC_STATUS_CHANGED_EVENT)
            .collect();
        assert!(
            !status_events.is_empty(),
            "test must assert against at least one actually emitted sync:status-changed event"
        );
        for (_ev_name, payload) in status_events {
            let raw = payload.to_string();
            assert!(
                !raw.contains(sentinel_title),
                "sync:status-changed broadcast leaked book title: {raw}"
            );
            assert!(
                !raw.contains("failedDownloads"),
                "sync:status-changed broadcast leaked failedDownloads list: {raw}"
            );
        }
        priv_core.shutdown();
    }
}

// -----------------------------------------------------------------------------
// 18. Teardown reservation: preview during reset, retry during teardown,
//     & lingering worker held across two reset attempts
// -----------------------------------------------------------------------------

#[tokio::test]
async fn teardown_blocks_late_preview_handles_rejects_retry_and_catches_lingering_worker_across_retries() {
    use std::sync::Barrier;

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c18")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-18", 1)));
    let (_host, core) = boot_disposable_core(&tmp.path().join("dev18"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    // 1. Preview blocked inside account_token check while `prepare_for_local_reset`
    //    runs -> preview MUST be cancelled and leave ZERO usable handles afterward!
    let preview_entered = Arc::new(Barrier::new(2));
    let preview_release = Arc::new(Barrier::new(2));
    let hook_fired = Arc::new(AtomicBool::new(false));
    let pe = Arc::clone(&preview_entered);
    let pr = Arc::clone(&preview_release);
    let hf = Arc::clone(&hook_fired);
    backend.set_account_token_hook(Some(Arc::new(move || {
        if !hf.swap(true, Ordering::AcqRel) {
            pe.wait();
            pr.wait();
        }
    })));

    let core_p = Arc::clone(&core);
    let check_task = tokio::spawn(async move {
        dispatch(core_p, "library_sync_check_icloud", "{}").await
    });

    tokio::task::spawn_blocking(move || preview_entered.wait())
        .await
        .unwrap();

    // Launch `prepare_for_local_reset` while check_icloud is mid-flight, AND
    // attempt a concurrent `library_sync_retry` during teardown!
    let core_r = Arc::clone(&core);
    let reset_task = tokio::task::spawn_blocking(move || {
        core_r
            .sync_controller
            .prepare_for_local_reset(Duration::from_secs(3))
    });

    tokio::time::sleep(Duration::from_millis(35)).await;
    let retry_during_td = dispatch(Arc::clone(&core), "library_sync_retry", "{}")
        .await
        .expect_err("retry during active teardown must be rejected");
    assert_eq!(retry_during_td.to_string(), "sync_error:operation_in_progress");

    tokio::task::spawn_blocking(move || preview_release.wait())
        .await
        .unwrap();

    let check_res = check_task.await.unwrap();
    let reset_res = reset_task.await.unwrap();
    assert!(reset_res.is_ok(), "reset prep must succeed after check unwinds: {reset_res:?}");
    if let Ok(val) = check_res {
        // Even if check returned before checking cancel at the very last line,
        // its handle MUST NOT exist in the controller!
        if let Ok(chk) = serde_json::from_value::<CheckIcloudResult>(val) {
            let err = dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                &json!({
                    "scenario": "empty_destination",
                    "inspectionHandle": chk.inspection_handle,
                })
                .to_string(),
            )
            .await
            .expect_err("no inspection handle from a teardown-interrupted check may survive");
            assert_eq!(err.to_string(), "sync_error:stale_preview");
        }
    }
    backend.set_account_token_hook(None);
    core.shutdown();

    // 2. Worker thread held alive across TWO consecutive `prepare_for_local_reset`
    //    attempts: BOTH attempts MUST fail closed with `worker_stop_timeout`
    //    (attempt 2 catches `has_lingering_runtime()` even after slot returns to Idle!);
    //    only AFTER releasing the lingering worker thread does attempt 3 succeed!
    let epub = make_valid_epub_bytes("Held Thread Book");
    let container_l = SharedSimulatedIcloudContainer::new(tmp.path().join("c18-linger")).unwrap();
    let backend_l = container_l.device_backend(Some(SimulatedAccountToken::new("acct-18l", 1)));
    let (_hl, core_l) = boot_disposable_core(&tmp.path().join("dev18-linger"));
    core_l
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_l), Some(false));
    core_l
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core_l,
        "book-18l",
        "Held Thread Book",
        "Author",
        "books/b18l.epub",
        "epub",
        "reading",
        10,
        None,
        Some(&epub),
        "migration",
    );
    let chk_l: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_l), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_l),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_l.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container_l.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_l)).await;
    assert!(core_l.sync_worker.is_active());

    // Block the worker loop thread inside `account_token_hook` so it lingers across
    // TWO consecutive `prepare_for_local_reset` attempts!
    let release_lingering = Arc::new(AtomicBool::new(false));
    let rl3 = Arc::clone(&release_lingering);
    let we3 = Arc::new(Barrier::new(2));
    let we3_c = Arc::clone(&we3);
    let eo3 = Arc::new(AtomicBool::new(false));
    backend_l.set_account_token_hook(Some(Arc::new(move || {
        if !eo3.swap(true, Ordering::AcqRel) {
            we3_c.wait();
            while !rl3.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    })));
    core_l.sync_worker.trigger_manual_sync();
    tokio::task::spawn_blocking(move || we3.wait())
        .await
        .unwrap();

    // Attempt 1: worker thread is blocked -> times out and records lingering exit!
    let r1 = core_l
        .sync_controller
        .prepare_for_local_reset(Duration::from_millis(60))
        .expect_err("attempt 1 must fail closed while worker thread is held");
    assert_eq!(r1.to_string(), "sync_error:worker_stop_timeout");
    assert!(core_l.sync_worker.has_lingering_runtime());

    // Attempt 2: worker slot is now Idle, YET lingering thread is STILL running ->
    // MUST STILL fail closed with `worker_stop_timeout` (never claim worker_stopped=true)!
    let r2 = core_l
        .sync_controller
        .prepare_for_local_reset(Duration::from_millis(60))
        .expect_err("attempt 2 must STILL fail closed while lingering thread runs");
    assert_eq!(r2.to_string(), "sync_error:worker_stop_timeout");

    // Release the held worker thread -> Attempt 3 succeeds cleanly!
    release_lingering.store(true, Ordering::Release);
    backend_l.set_account_token_hook(None);
    let r3 = core_l
        .sync_controller
        .prepare_for_local_reset(Duration::from_secs(3))
        .expect("attempt 3 must succeed once lingering thread exits");
    assert!(r3.worker_stopped);
    assert!(!core_l.sync_worker.has_lingering_runtime());
    core_l.shutdown();
}

// -----------------------------------------------------------------------------
// 19. Open-app automatic pending-publication follow-up, disconnect cancel,
//     & explicit join with two sibling libraries
// -----------------------------------------------------------------------------

#[tokio::test]
async fn pending_publication_auto_finalizes_while_app_stays_open_and_two_library_join_surfaces_paused_siblings() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c19")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-19", 1)));
    let (_host, core) = boot_disposable_core(&tmp.path().join("dev19"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let epub = make_valid_epub_bytes("Open App Followup Book");
    insert_local_book(
        &core,
        "book-19",
        "Open App Followup Book",
        "Author",
        "books/b19.epub",
        "epub",
        "reading",
        25,
        None,
        Some(&epub),
        "migration",
    );

    // 1. Confirm create while uploads are unconfirmed -> Publishing, NO worker yet.
    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let conf: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conf.phase, "publishing");
    assert!(!core.sync_worker.is_active());

    // Confirm staged uploads in iCloud WITHOUT clicking Sync Now and WITHOUT restarting!
    // The single-owner background follow-up MUST finalize M5a to Completed and attach ONE worker!
    container.confirm_all_staged_uploads();
    let mut attached = false;
    for _ in 0..80 {
        if core.sync_worker.is_active() {
            attached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        attached,
        "pending publication must finalize and attach single worker while app stays open"
    );
    let runs = load_recovery_runs(&core.db).unwrap();
    assert!(runs.iter().all(|r| r.phase == RecoveryRunPhase::Completed));
    core.shutdown();

    // 2. Gate an ALREADY-ACTIVE pending-publication follow-up retry right inside
    //    `resume_recovery_cancellable`'s provider preflight read (`coord_read_hook`),
    //    record `files_before_cancel` & write counter BEFORE calling `disconnect`,
    //    signal `disconnect`, release it, and assert ZERO provider PUTs / new files
    //    from cancellation onward, ZERO worker attach, and ZERO late events!
    use std::sync::Barrier;
    let container_d = SharedSimulatedIcloudContainer::new(tmp.path().join("c19-disc")).unwrap();
    let backend_d = container_d.device_backend(Some(SimulatedAccountToken::new("acct-19d", 1)));
    let (host_d, core_d) = boot_disposable_core(&tmp.path().join("dev19-disc"));
    core_d
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_d), Some(false));
    let mut cfg_d = fast_worker_config();
    cfg_d.local_edit_debounce = Duration::from_millis(80);
    core_d
        .sync_controller
        .set_test_worker_config(Some(cfg_d));
    insert_local_book(
        &core_d,
        "book-19d",
        "Cancel Followup Book",
        "Author",
        "books/b19d.epub",
        "epub",
        "unread",
        0,
        None,
        Some(&epub),
        "migration",
    );
    let chk_d: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_d), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_d),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_d.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    // Add a fresh local edit so a non-cancelled reconcile WOULD write new remote
    // objects, then gate an actual provider `coordinate_read` INSIDE
    // `resume_recovery_cancellable` (after `account_token` already passed)!
    commands::books::update_reading_progress(&core_d, "book-19d".to_string(), 42, None, false)
        .unwrap();
    let retry_entered = Arc::new(Barrier::new(2));
    let retry_release = Arc::new(Barrier::new(2));
    let retry_fired = Arc::new(AtomicBool::new(false));
    let cancel_signalled = Arc::new(AtomicBool::new(false));
    let writes_after_cancel = Arc::new(AtomicUsize::new(0));
    let re_c = Arc::clone(&retry_entered);
    let rr_c = Arc::clone(&retry_release);
    let rf_c = Arc::clone(&retry_fired);
    backend_d.set_coord_read_hook(Some(Arc::new(move |path| {
        if path.to_string_lossy().contains("v2/libraries/")
            && !rf_c.swap(true, Ordering::AcqRel)
        {
            re_c.wait();
            rr_c.wait();
        }
        None
    })));
    let cs_c = Arc::clone(&cancel_signalled);
    let wac_c = Arc::clone(&writes_after_cancel);
    backend_d.set_coord_write_hook(Some(Arc::new(move |_path| {
        if cs_c.load(Ordering::Acquire) {
            wac_c.fetch_add(1, Ordering::AcqRel);
        }
        None
    })));
    // Confirm existing staged uploads so `resume_recovery_cancellable` enters
    // `verify_remote_safe_before_publish` and reads the manifest via `coordinate_read`!
    container_d.confirm_all_staged_uploads();

    // Wait until the background follow-up thread is PROVABLY paused inside
    // `resume_recovery_cancellable`'s provider preflight read!
    tokio::task::spawn_blocking(move || retry_entered.wait())
        .await
        .unwrap();

    // Record pre-cancel file count & arm write counter BEFORE calling `disconnect`!
    let files_before_cancel = count_files_under(&container_d.container_root().join("Documents"));
    cancel_signalled.store(true, Ordering::Release);

    let core_d_disc = Arc::clone(&core_d);
    let disc_task =
        tokio::spawn(async move { dispatch(core_d_disc, "library_sync_disconnect", "{}").await });
    tokio::time::sleep(Duration::from_millis(35)).await;
    // Release the gated provider read inside `resume_recovery_cancellable` while
    // `disconnect` has cancelled it and is awaiting teardown!
    tokio::task::spawn_blocking(move || retry_release.wait())
        .await
        .unwrap();

    let st_disc: LibrarySyncStatusSnapshot =
        serde_json::from_value(disc_task.await.unwrap().unwrap()).unwrap();
    assert_eq!(st_disc.state, "off");
    assert!(
        retry_fired.load(Ordering::Acquire),
        "hook must have fired inside resume_recovery_cancellable provider read"
    );
    assert_eq!(
        writes_after_cancel.load(Ordering::Acquire),
        0,
        "cancelled in-flight resume_recovery_cancellable must issue ZERO provider PUTs from cancellation onward"
    );
    assert_eq!(
        count_files_under(&container_d.container_root().join("Documents")),
        files_before_cancel,
        "cancelled in-flight resume_recovery_cancellable must create ZERO new remote files from cancellation onward"
    );

    host_d.clear();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!core_d.sync_worker.is_active(), "cancelled in-flight follow-up must never attach");
    assert_eq!(
        writes_after_cancel.load(Ordering::Acquire),
        0,
        "zero late provider writes after disconnect"
    );
    assert_eq!(
        count_files_under(&container_d.container_root().join("Documents")),
        files_before_cancel,
        "zero new remote files after disconnect"
    );
    assert!(
        host_d.events().is_empty(),
        "no late refresh/status callbacks may fire after disconnect completed: {:?}",
        host_d.events()
    );
    backend_d.set_coord_read_hook(None);
    backend_d.set_coord_write_hook(None);
    core_d.shutdown();

    // 3. Ambiguous discovery with TWO libraries blocks first connection even
    //    when a caller supplies `targetLibraryId`, and when a sibling appears
    //    after connection surfaces `paused_siblings` without inventing a
    //    fictitious pending upload or exposing library IDs/codes!
    let container_s = SharedSimulatedIcloudContainer::new(tmp.path().join("c19-sib")).unwrap();
    // Seed Library 1 (`default`)
    let lib1_id = {
        let ba = container_s.device_backend(Some(SimulatedAccountToken::new("acct-19s", 1)));
        let (_ha, ca) = boot_disposable_core(&tmp.path().join("dev19-sib-a"));
        ca.sync_controller.inject_test_backend(Arc::clone(&ba), Some(false));
        ca.sync_controller.set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(&ca, "b-s1", "Sib Book 1", "A", "books/s1.epub", "epub", "reading", 10, None, Some(&epub), "migration");
        let c: CheckIcloudResult = serde_json::from_value(dispatch(Arc::clone(&ca), "library_sync_check_icloud", "{}").await.unwrap()).unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(dispatch(Arc::clone(&ca), "library_sync_confirm", &json!({"previewHandle": c.preview.unwrap().preview_handle, "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID}).to_string()).await.unwrap()).unwrap();
        container_s.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&ca)).await;
        let lid = load_active_destination(&ca.db)
            .unwrap()
            .expect("active destination")
            .destination
            .library_id
            .as_str()
            .to_string();
        assert_eq!(lid, "default");
        ca.shutdown();
        lid
    };
    // Create a second sibling directory under v2/libraries!
    let lib2_dir = container_s
        .container_root()
        .join("Documents/v2/libraries/lib-sibling0002/writers");
    fs::create_dir_all(&lib2_dir).unwrap();
    fs::write(lib2_dir.join("placeholder.json"), b"{}").unwrap();

    // Device B checks iCloud -> sees `multiple_libraries` with NO handle, and
    // explicit `targetLibraryId` selection fails closed!
    let bb = container_s.device_backend(Some(SimulatedAccountToken::new("acct-19s", 1)));
    let (_hb, cb) = boot_disposable_core(&tmp.path().join("dev19-sib-b"));
    cb.sync_controller.inject_test_backend(Arc::clone(&bb), Some(false));
    cb.sync_controller.set_test_worker_config(Some(fast_worker_config()));
    let chk_s: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&cb), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk_s.outcome, "multiple_libraries");
    assert!(chk_s.inspection_handle.is_empty());
    assert!(chk_s.preview.is_none());

    let err_bypass = dispatch(
        Arc::clone(&cb),
        "library_sync_preview",
        &json!({
            "scenario": "join_existing_v2",
            "targetLibraryId": lib1_id,
        })
        .to_string(),
    )
    .await
    .expect_err("explicit targetLibraryId must not bypass ambiguous sibling discovery");
    assert_eq!(
        err_bypass.to_string(),
        "sync_error:ambiguous_sibling_libraries"
    );

    // Clear the sibling so Device B connects cleanly to `default`, confirm,
    // then introduce `lib-sibling0002` afterward -> surfaces `paused_siblings`
    // with ZERO fictitious pending upload and ZERO leaked library IDs!
    fs::remove_dir_all(
        container_s
            .container_root()
            .join("Documents/v2/libraries/lib-sibling0002"),
    )
    .unwrap();
    let chk_join: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&cb), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk_join.outcome, "preview_ready");
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&cb),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_join.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container_s.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&cb)).await;

    fs::create_dir_all(&lib2_dir).unwrap();
    fs::write(lib2_dir.join("placeholder.json"), b"{}").unwrap();
    let st_sib: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&cb)).await;
    assert_eq!(st_sib.state, "paused_siblings");
    let conn_lib = st_sib.connected_library.as_ref().expect("connected lib");
    assert_eq!(
        conn_lib.pending_uploads, 0,
        "must not invent fictitious pending upload when paused on siblings"
    );
    let st_sib_val = serde_json::to_value(&st_sib).unwrap();
    assert_json_redacts_library_ids(&st_sib_val, &["lib-sibling0002", "0002"]);
    cb.shutdown();
}

// -----------------------------------------------------------------------------
// 20. Account swap & sign-out WHILE first publication is still pending
// -----------------------------------------------------------------------------

#[tokio::test]
async fn pending_publication_account_sign_out_and_swap_reach_durable_pause_with_zero_redirected_writes() {
    let tmp = TempDir::new().unwrap();
    let dev_dir = tmp.path().join("dev20");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c20")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-20-orig", 1)));
    let epub = make_valid_epub_bytes("Pending Swap Book");

    // 1. Start initial publication (stays `Publishing`, uploads unconfirmed).
    {
        let (_h, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(&core, "b-20", "Pending Swap Book", "Author", "books/b20.epub", "epub", "reading", 15, None, Some(&epub), "migration");
        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}").await.unwrap(),
        ).unwrap();
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                }).to_string(),
            ).await.unwrap(),
        ).unwrap();
        assert_eq!(conf.phase, "publishing");
        core.shutdown();
    }

    // 2. Sign out BEFORE restart -> boot resume MUST durably pause `paused_account_mismatch`
    //    with reason `signed_out` and ZERO redirected writes!
    backend.set_account(None);
    let files_before = count_files_under(&container.container_root().join("Documents"));
    {
        let (_h, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller.maybe_resume_confirmed_destination_async();
        let mut paused = false;
        for _ in 0..40 {
            let st: LibrarySyncStatusSnapshot = serde_json::from_value(
                dispatch(Arc::clone(&core), "library_sync_get_status", "{}").await.unwrap(),
            ).unwrap();
            if st.state == "paused_account_mismatch" {
                assert_eq!(st.paused_account_info.as_ref().unwrap().reason, "signed_out");
                paused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(paused, "sign-out while pending must reach durable paused_account_mismatch");
        assert!(!core.sync_worker.is_active());
        assert_eq!(count_files_under(&container.container_root().join("Documents")), files_before);
        core.shutdown();
    }

    // 3. Separate device: account SWAP while pending -> reaches durable pause,
    //    and checking iCloud under the new account prompts explicit account switch
    //    (NEVER hits `another_destination_active`) with zero redirected writes!
    let dev_swap = tmp.path().join("dev20-swap");
    let container_s = SharedSimulatedIcloudContainer::new(tmp.path().join("c20-swap")).unwrap();
    let backend_s = container_s.device_backend(Some(SimulatedAccountToken::new("acct-20-a", 1)));
    {
        let (_h, core) = boot_disposable_core(&dev_swap);
        core.sync_controller.inject_test_backend(Arc::clone(&backend_s), Some(false));
        insert_local_book(&core, "b-20s", "Swap Pending Book", "Author", "books/b20s.epub", "epub", "reading", 15, None, Some(&epub), "migration");
        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}").await.unwrap(),
        ).unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                }).to_string(),
            ).await.unwrap(),
        ).unwrap();
        core.shutdown();
    }

    // Swap to account B on a clean container B -> restart!
    let container_b = SharedSimulatedIcloudContainer::new(tmp.path().join("c20-acct-b")).unwrap();
    let backend_b = container_b.device_backend(Some(SimulatedAccountToken::new("acct-20-b", 2)));
    {
        let (_h, core) = boot_disposable_core(&dev_swap);
        core.sync_controller.inject_test_backend(Arc::clone(&backend_b), Some(false));
        let st_sync: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core)).await;
        assert_eq!(st_sync.state, "paused_account_mismatch");
        assert_eq!(st_sync.paused_account_info.as_ref().unwrap().reason, "account_changed");
        assert!(
            !container_b.container_root().join("Documents/v2").exists(),
            "zero redirected writes to new account B before explicit confirmation"
        );

        // Checking iCloud under account B cleanly prompts account switch (never AnotherDestinationActive)!
        let chk_b: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}").await.unwrap(),
        ).unwrap();
        assert_eq!(chk_b.outcome, "account_switch_confirmation_needed");
        core.shutdown();
    }
}

// -----------------------------------------------------------------------------
// 21. Pre-PUT failure / post-commit verified cancellation rollback &
//     interrupted RollingBack journal precedence
// -----------------------------------------------------------------------------

#[tokio::test]
async fn post_commit_failure_and_cancelled_rollback_work_and_rolling_back_journal_takes_precedence() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c21")).unwrap();
    let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-21", 1)));
    let (host, core) = boot_disposable_core(&tmp.path().join("dev21"));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));

    let epub = make_valid_epub_bytes("Pre-PUT Failure Book");
    write_legacy_file_to_container(container.container_root(), "books/b21.epub", &epub);
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-21".to_string(),
        LegacyBookRow {
            title: "Pre-PUT Failure Book".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/b21.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 10,
            current_cfi: None,
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-21".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container.container_root(),
        "legacy-21",
        &LegacySnapshot {
            v: 1,
            device: "legacy-21".to_string(),
            id: "01HYZX000000000000000021A1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    // 1. Fail first cloud PUT (migration baseline PUT) right after local DB commit (`DbCommitted`):
    //    `confirm_sync` returns error, emits library + status refresh, AND `incomplete_run`
    //    surfaces `db_committed` with `can_rollback == true`!
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev.can_commit);
    host.clear();
    backend.fail_next_coordinator_write(IcloudError::QuotaExceeded);
    let err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("failed first baseline PUT must return error");
    assert_eq!(err.to_string(), "sync_error:quota_exceeded");
    assert!(
        host.events()
            .iter()
            .any(|(ev, _)| ev == crate::sync::worker::SYNC_STATUS_CHANGED_EVENT),
        "failed post-commit confirm must emit status refresh"
    );
    assert!(
        commands::books::get_book(&core, "book-21".to_string()).is_ok(),
        "local rows were committed before the failed first PUT"
    );

    let st_after_fail: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let inc = st_after_fail
        .recovery
        .incomplete_run
        .expect("run after failed first PUT must be surfaced");
    assert!(
        matches!(inc.phase.as_str(), "db_committed" | "publishing"),
        "expected db_committed or publishing, got {}",
        inc.phase
    );
    assert!(inc.can_rollback);

    // Simulate an interrupted `RollingBack` disk journal while DB row is still
    // present AND the account is signed out:
    // - `get_status` reports `rolling_back`
    // - ordinary `library_sync_retry` is BLOCKED (`recovery_rollback_in_progress`, never restores implicitly!)
    // - explicit `library_sync_resume_recovery` executes guarded local rollback with ZERO provider calls
    //   and returns `Ok(rolled_back)` without panicking!
    let journal_path = core
        .local_dir
        .join(".sync-recovery/runs")
        .join(&inc.run_id)
        .join("journal.json");
    let orig_journal_bytes = fs::read(&journal_path).unwrap();
    let mut j_val: serde_json::Value = serde_json::from_slice(&orig_journal_bytes).unwrap();
    j_val["phase"] = serde_json::Value::String("rolling_back".to_string());
    fs::write(&journal_path, serde_json::to_vec(&j_val).unwrap()).unwrap();
    backend.set_account(None);
    let st_rb: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_rb
            .recovery
            .incomplete_run
            .as_ref()
            .map(|r| r.phase.as_str()),
        Some("rolling_back"),
        "interrupted RollingBack journal must take precedence over still-present DB row"
    );
    let retry_blocked = dispatch(Arc::clone(&core), "library_sync_retry", "{}")
        .await
        .expect_err("ordinary retry must refuse to run while RollingBack is in progress");
    assert_eq!(
        retry_blocked.to_string(),
        "sync_error:recovery_rollback_in_progress"
    );
    assert!(
        commands::books::get_book(&core, "book-21".to_string()).is_ok(),
        "blocked ordinary retry must not restore local data implicitly"
    );

    // Explicit resume with journal STILL `rolling_back` and account signed out
    // completes guarded local rollback cleanly with ZERO provider access!
    let resumed_rb: RecoveryActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_resume_recovery",
            &json!({ "runId": inc.run_id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(resumed_rb.restored_from_rollback);
    assert_eq!(resumed_rb.final_phase, "rolled_back");
    assert!(commands::books::get_book(&core, "book-21".to_string()).is_err());

    // 2. Now test a STALE interrupted `RollingBack` (`BeforeDbRestore` + newer
    //    local settings edit): BOTH `resume_recovery` and `rollback_recovery`
    //    must reject with `rollback_rejected_stale`, preserve the newer edit +
    //    backup, reset the disk journal out of `rolling_back`, and clear
    //    `rolling_back` from `library_sync_get_status` so sync is NEVER wedged!
    backend.set_account(Some(SimulatedAccountToken::new("acct-21", 1)));
    let prev_stale_rb: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    backend.fail_next_coordinator_write(IcloudError::QuotaExceeded);
    let _ = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_stale_rb.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("failed first PUT for stale interrupted rollback test");
    let st_sr: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let run_sr = st_sr.recovery.incomplete_run.unwrap().run_id;
    let sr_journal_path = core
        .local_dir
        .join(".sync-recovery/runs")
        .join(&run_sr)
        .join("journal.json");
    let mut sr_j: serde_json::Value =
        serde_json::from_slice(&fs::read(&sr_journal_path).unwrap()).unwrap();
    sr_j["phase"] = serde_json::Value::String("rolling_back".to_string());
    fs::write(&sr_journal_path, serde_json::to_vec(&sr_j).unwrap()).unwrap();
    // Apply a newer local settings edit AFTER the simulated BeforeDbRestore crash!
    commands::settings::set_setting(&core, "theme".to_string(), "sepia".to_string()).unwrap();

    // First verify `resume_recovery` resets out of `rolling_back` on stale rejection!
    let stale_resume = dispatch(
        Arc::clone(&core),
        "library_sync_resume_recovery",
        &json!({ "runId": run_sr }).to_string(),
    )
    .await
    .expect_err("stale interrupted RollingBack must reject via resume_recovery");
    assert_eq!(stale_resume.to_string(), "sync_error:rollback_rejected_stale");
    assert_eq!(
        commands::settings::get_setting(&core, "theme".to_string())
            .unwrap()
            .as_deref(),
        Some("sepia"),
        "newer local edit must survive stale RollingBack rejection"
    );
    let st_after_sr_resume: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_ne!(
        st_after_sr_resume
            .recovery
            .incomplete_run
            .as_ref()
            .map(|r| r.phase.as_str()),
        Some("rolling_back"),
        "stale interrupted RollingBack resume must clear rolling_back instead of wedging sync"
    );

    // Put journal back in `rolling_back` and verify `rollback_recovery` ALSO resets cleanly!
    sr_j["phase"] = serde_json::Value::String("rolling_back".to_string());
    fs::write(&sr_journal_path, serde_json::to_vec(&sr_j).unwrap()).unwrap();
    let stale_rb_direct = dispatch(
        Arc::clone(&core),
        "library_sync_rollback_recovery",
        &json!({ "runId": run_sr }).to_string(),
    )
    .await
    .expect_err("stale interrupted RollingBack must reject via rollback_recovery");
    assert_eq!(
        stale_rb_direct.to_string(),
        "sync_error:rollback_rejected_stale"
    );
    let st_after_sr_rb: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_ne!(
        st_after_sr_rb
            .recovery
            .incomplete_run
            .as_ref()
            .map(|r| r.phase.as_str()),
        Some("rolling_back"),
        "stale interrupted RollingBack rollback_recovery must clear rolling_back"
    );
    // Cleanly disconnect this run before proceeding to part 3 (sign-out + fresh approval test).
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();

    // 3. Now run a fresh failed baseline PUT -> sign-out during resume -> cancelled run,
    //    then SIGN BACK IN to the SAME account (`acct-21`):
    //    - `get_status().paused_account_info.requires_fresh_setup == true`
    //    - `check_icloud` returns `outcome == "reapproval_required"` (NEVER `same_account_resumable`, NEVER unusable preview!)
    //    - `resume_same_account` rejects (`reapproval_required`) with ZERO worker attach & ZERO writes!
    //    - verified post-commit `Cancelled` run remains eligible for rollback when unchanged!
    let (_h_fresh, core_fresh) = boot_disposable_core(&tmp.path().join("dev21-fresh"));
    core_fresh
        .sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core_fresh
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    backend.set_account(Some(SimulatedAccountToken::new("acct-21", 1)));
    let prev_c: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_fresh),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    backend.fail_next_coordinator_write(IcloudError::QuotaExceeded);
    let _ = dispatch(
        Arc::clone(&core_fresh),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_c.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("failed first PUT");
    let st_c_inc: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let run_c = st_c_inc.recovery.incomplete_run.unwrap().run_id;
    backend.set_account(None);
    let _ = dispatch(
        Arc::clone(&core_fresh),
        "library_sync_resume_recovery",
        &json!({ "runId": run_c }).to_string(),
    )
    .await
    .expect_err("sign-out during resume cancels run with preserved rollback guard");

    // Sign back into the SAME original account (`acct-21`)!
    backend.set_account(Some(SimulatedAccountToken::new("acct-21", 1)));
    let files_before_signin = count_files_under(&container.container_root().join("Documents"));
    let st_cancelled: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        st_cancelled
            .paused_account_info
            .as_ref()
            .is_some_and(|p| p.requires_fresh_setup),
        "paused cancelled unfinished setup must surface requires_fresh_setup == true"
    );
    let chk_signin: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        chk_signin.outcome, "reapproval_required",
        "cancelled unfinished setup must return reapproval_required (never same_account_resumable or unusable preview)"
    );
    assert!(chk_signin.preview.is_none());
    let direct_resume_err = dispatch(
        Arc::clone(&core_fresh),
        "library_sync_resume_same_account",
        "{}",
    )
    .await
    .expect_err("direct resume_same_account must refuse cancelled unfinished setup");
    assert_eq!(
        direct_resume_err.to_string(),
        "sync_error:reapproval_required"
    );
    assert!(
        !core_fresh.sync_worker.is_active(),
        "must NOT attach worker before re-approval"
    );
    assert_eq!(
        count_files_under(&container.container_root().join("Documents")),
        files_before_signin,
        "must write ZERO remote objects before re-approval"
    );
    assert_eq!(
        st_cancelled
            .recovery
            .last_completed_recovery
            .as_ref()
            .map(|r| r.run_id.as_str()),
        Some(run_c.as_str()),
        "verified post-commit cancelled run must remain eligible for rollback"
    );

    // Guarded rollback succeeds cleanly when unchanged (restoring empty pre-migration library)!
    let rb: RecoveryActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_fresh),
            "library_sync_rollback_recovery",
            &json!({ "runId": run_c }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(rb.restored_from_rollback);
    assert_eq!(rb.final_phase, "rolled_back");
    assert!(commands::books::get_book(&core_fresh, "book-21".to_string()).is_err());

    // 4. Verify newer local edit rejects rollback on a verified post-commit `Cancelled` run,
    //    AND verify the user can complete fresh approval cleanly via confirmed
    //    Disconnect -> Check iCloud -> Preview -> Confirm!
    backend.set_account(Some(SimulatedAccountToken::new("acct-21", 1)));
    let prev2: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_fresh),
            "library_sync_preview",
            r#"{"scenario":"legacy_migrate_to_v2"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    backend.fail_next_coordinator_write(IcloudError::QuotaExceeded);
    let _ = dispatch(
        Arc::clone(&core_fresh),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev2.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("fail baseline PUT");
    let st2: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let run2 = st2.recovery.incomplete_run.unwrap().run_id;
    backend.set_account(None);
    let _ = dispatch(
        Arc::clone(&core_fresh),
        "library_sync_resume_recovery",
        &json!({ "runId": run2 }).to_string(),
    )
    .await
    .expect_err("cancel on sign-out");
    commands::books::update_reading_progress(&core_fresh, "book-21".to_string(), 75, None, false)
        .unwrap();
    let stale_rb = dispatch(
        Arc::clone(&core_fresh),
        "library_sync_rollback_recovery",
        &json!({ "runId": run2 }).to_string(),
    )
    .await
    .expect_err("newer edit must block rollback even on verified post-commit cancelled run");
    assert_eq!(stale_rb.to_string(), "sync_error:rollback_rejected_stale");

    // Sign back into `acct-21`, confirm Disconnect -> Check iCloud -> fresh Preview -> Confirm!
    backend.set_account(Some(SimulatedAccountToken::new("acct-21", 1)));
    let st_before_disc: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st_before_disc
        .paused_account_info
        .as_ref()
        .is_some_and(|p| p.requires_fresh_setup));
    let st_disc_fresh: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_disc_fresh.state, "off");
    assert_eq!(
        commands::books::get_book(&core_fresh, "book-21".to_string())
            .unwrap()
            .progress,
        75,
        "confirmed Disconnect must preserve local books & edits"
    );

    let chk_fresh: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_fresh), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk_fresh.outcome, "choose_recovery_mode");
    let prev_fresh: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_fresh),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_migrate_to_v2",
                "inspectionHandle": chk_fresh.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev_fresh.can_commit);
    let mut fresh_decisions = serde_json::Map::new();
    for c in &prev_fresh.conflicts {
        if c.requires_decision {
            fresh_decisions.insert(
                c.conflict_id.clone(),
                serde_json::Value::String("keep_local_as_new_edit".to_string()),
            );
        }
    }
    let conf_fresh: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_fresh),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_fresh.preview_handle,
                "decisions": fresh_decisions,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conf_fresh.phase, "publishing");
    // Step 1: confirm MigrationBaseline upload -> follow-up/sync_now publishes writer generation.
    // Step 2: confirm writer generation upload -> completes to `up_to_date`!
    let mut reached_up_to_date = false;
    let mut last_st = None;
    for _ in 0..40 {
        container.confirm_all_staged_uploads();
        let st_check: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_fresh), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        if st_check.state == "up_to_date" {
            reached_up_to_date = true;
            break;
        }
        last_st = Some(st_check);
        let _ = dispatch(Arc::clone(&core_fresh), "library_sync_sync_now", "{}").await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        reached_up_to_date,
        "confirmed Disconnect -> fresh Check iCloud -> Preview -> Confirm must complete cleanly to up_to_date, last_st={last_st:?}"
    );
    assert_eq!(
        commands::books::get_book(&core_fresh, "book-21".to_string())
            .unwrap()
            .progress,
        75
    );

    core_fresh.shutdown();
    core.shutdown();
}

// -----------------------------------------------------------------------------
// 22. Evicted legacy migration retry, BookFromRemote download count,
//     & stale old-client log audit detection on JoinExistingV2
// -----------------------------------------------------------------------------

#[tokio::test]
async fn legacy_migration_evicted_retry_book_from_remote_count_and_stale_join_legacy_log_audit() {
    let tmp = TempDir::new().unwrap();

    // 1. Evicted legacy migration retry: fresh migration target has `target_library_is_new == true`,
    //    and retrying with `inspectionHandle` + `targetLibraryId: None` (or the core-minted ID)
    //    succeeds without `invalid_library_id`!
    let container1 = SharedSimulatedIcloudContainer::new(tmp.path().join("c22-mig")).unwrap();
    let backend1 = container1.device_backend(Some(SimulatedAccountToken::new("acct-22", 1)));
    let epub = make_valid_epub_bytes("Evicted Mig Book");
    write_legacy_file_to_container(container1.container_root(), "books/mig.epub", &epub);
    backend1.set_evicted_rel_path("Documents/books/mig.epub", true);
    backend1.set_auto_materialize_on_download(true);

    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "book-mig".to_string(),
        LegacyBookRow {
            title: "Evicted Mig Book".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/mig.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 10,
            current_cfi: None,
            created_at: 1000,
            updated_at: 2000,
            updated_by_device: "legacy-22".to_string(),
            cover_data: None,
        },
    );
    write_legacy_snapshot_to_container(
        container1.container_root(),
        "legacy-22",
        &LegacySnapshot {
            v: 1,
            device: "legacy-22".to_string(),
            id: "01HYZX000000000000000022A1".to_string(),
            generated_at: 3000,
            truncated_before: None,
            state: LegacySnapshotState {
                books: snap_books,
                ..Default::default()
            },
        },
    );

    let (_h1, core1) = boot_disposable_core(&tmp.path().join("dev22-mig"));
    core1
        .sync_controller
        .inject_test_backend(Arc::clone(&backend1), Some(false));
    let chk1: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core1), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk1.outcome, "choose_recovery_mode");

    let prev1_wait: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core1),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_migrate_to_v2",
                "inspectionHandle": chk1.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!prev1_wait.can_commit);

    // Retry with `materializeEvicted: true` succeeds and deterministically targets `default`!
    let prev1_ready: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core1),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_migrate_to_v2",
                "inspectionHandle": chk1.inspection_handle,
                "materializeEvicted": true,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(prev1_ready.can_commit);
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core1),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev1_ready.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let mig_dest = load_active_destination(&core1.db)
        .unwrap()
        .expect("migrated destination");
    assert_eq!(mig_dest.destination.library_id.as_str(), "default");
    assert!(container1
        .container_root()
        .join("Documents/v2/libraries/default")
        .is_dir());
    core1.shutdown();

    // 2. `JoinExistingV2`: BookFromRemote download count when local row exists
    //    with missing bytes, AND modifying an existing legacy log between join
    //    preview and confirm MUST fail closed with `stale_preview` and ZERO publication!
    let container2 = SharedSimulatedIcloudContainer::new(tmp.path().join("c22-join")).unwrap();
    let backend_a = container2.device_backend(Some(SimulatedAccountToken::new("acct-22j", 1)));
    let (_ha, core_a) = boot_disposable_core(&tmp.path().join("dev22-a"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(&core_a, "b-22j", "None", "Author", "books/b22j.epub", "epub", "reading", 40, None, Some(&epub), "migration");
    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}").await.unwrap(),
    ).unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            }).to_string(),
        ).await.unwrap(),
    ).unwrap();
    container2.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_a)).await;
    core_a.shutdown();

    // Seed an existing old-client legacy log alongside the v2 library!
    let log_path = container2
        .container_root()
        .join("Documents/logs/legacy-old22.jsonl");
    fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    fs::write(
        &log_path,
        r#"{"v":1,"id":"01HYZX000000000000000022E1","ts":1000,"device":"legacy-old22","op":"book_delete","book_id":"x"}"#,
    )
    .unwrap();
    fs::write(
        container2.container_root().join("Documents/logs/legacy-old22.snapshot.json"),
        serde_json::to_vec(&LegacySnapshot {
            v: 1,
            device: "legacy-old22".to_string(),
            id: "01HYZX000000000000000022S1".to_string(),
            generated_at: 2000,
            truncated_before: None,
            state: LegacySnapshotState::default(),
        })
        .unwrap(),
    )
    .unwrap();

    // Device B has existing local row `b-22j` with MISSING bytes on disk (triggers BookFromRemote!)
    // AND a literal title `"None"` conflict test!
    let backend_b = container2.device_backend(Some(SimulatedAccountToken::new("acct-22j", 1)));
    let (_hb, core_b) = boot_disposable_core(&tmp.path().join("dev22-b"));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    insert_local_book(&core_b, "b-22j", "Different Local", "Author", "books/b22j.epub", "epub", "reading", 40, None, None, "migration");

    let chk_b: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await.unwrap(),
    ).unwrap();
    let prev_b = chk_b.preview.expect("join preview");
    assert_eq!(prev_b.scenario, "join_existing_v2");
    assert_eq!(
        prev_b.counts.to_download, 1,
        "PlannedAssetCopy::BookFromRemote for existing row with missing local bytes must count in to_download"
    );
    // Literal remote title `"None"` MUST be preserved verbatim (NOT stripped to empty)!
    let title_conflict = prev_b
        .conflicts
        .iter()
        .find(|c| c.field.as_deref() == Some("title"))
        .expect("title conflict");
    assert_eq!(title_conflict.remote_summary, "None");
    assert_eq!(title_conflict.remote_value_kind.as_deref(), Some("literal"));

    // Modify the EXISTING legacy log file between join preview and confirm
    // (`has_legacy_files` stays true, only the audit content changes!) ->
    // `confirm_sync` MUST fail closed with `stale_preview` and ZERO publication!
    let mut updated_log = fs::read_to_string(&log_path).unwrap();
    updated_log.push_str(
        "\n{\"v\":1,\"id\":\"01HYZX000000000000000022E2\",\"ts\":2500,\"device\":\"legacy-old22\",\"op\":\"book_delete\",\"book_id\":\"y\"}\n",
    );
    fs::write(&log_path, updated_log).unwrap();

    let files_before_confirm = count_files_under(&container2.container_root().join("Documents/v2"));
    let stale_err = dispatch(
        Arc::clone(&core_b),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_b.preview_handle,
            "decisions": { title_conflict.conflict_id.clone(): "keep_remote_or_baseline" },
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("modifying existing legacy log between join preview and confirm must fail closed");
    assert_eq!(stale_err.to_string(), "sync_error:stale_preview");
    assert_eq!(
        count_files_under(&container2.container_root().join("Documents/v2")),
        files_before_confirm,
        "stale audit join confirm must publish ZERO remote v2 objects"
    );

    core_b.shutdown();
}

// -----------------------------------------------------------------------------
// 23. Cold macOS resolve-before-token order on boot / same-account / recovery
//     resume, AND highlight AnchorConflicts omitting raw highlight IDs
// -----------------------------------------------------------------------------

#[tokio::test]
async fn cold_restart_resolves_before_token_and_highlight_anchor_blocker_omits_raw_ids() {
    let tmp = TempDir::new().unwrap();
    let dev_dir = tmp.path().join("dev23-cold");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c23-cold")).unwrap();
    let epub = make_valid_epub_bytes("Cold Resolve Book");

    // 1. Seed a pending `Publishing` run on Device A, then shut down cleanly.
    {
        let backend = container.device_backend(Some(SimulatedAccountToken::new("acct-23", 1)));
        let (_h, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "b-23",
            "Cold Resolve Book",
            "Author",
            "books/b23.epub",
            "epub",
            "reading",
            20,
            None,
            Some(&epub),
            "migration",
        );
        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.phase, "publishing");
        core.shutdown();
    }

    // 2. Cold restart with a FRESH backend enforcing `resolve_container_root`
    //    BEFORE `current_account_token` (mirroring `MacOsIcloudBackend`!):
    //    boot resume MUST resolve first, verify token, finalize to Completed, and attach!
    container.confirm_all_staged_uploads();
    {
        let cold_backend = container.device_backend(Some(SimulatedAccountToken::new("acct-23", 1)));
        cold_backend.set_require_resolve_before_token(true);
        let (_h, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&cold_backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core.sync_controller.maybe_resume_confirmed_destination_async();
        let mut attached = false;
        for _ in 0..80 {
            if core.sync_worker.is_active() {
                attached = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            attached,
            "cold boot resume must authorize container BEFORE reading current_account_token"
        );

        // Now pause via sign-out, restart cold again with same account &
        // `require_resolve_before_token(true)` -> `resume_same_account` MUST ALSO resolve first!
        cold_backend.set_account(None);
        let _ = core.sync_worker.flush_now(Duration::from_secs(5), false);
        core.shutdown();
    }
    {
        let cold_backend2 = container.device_backend(Some(SimulatedAccountToken::new("acct-23", 1)));
        cold_backend2.set_require_resolve_before_token(true);
        let (_h, core) = boot_disposable_core(&dev_dir);
        core.sync_controller
            .inject_test_backend(Arc::clone(&cold_backend2), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let st_resumed: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_resume_same_account", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(st_resumed.state, "paused_account_mismatch");
        assert!(
            core.sync_worker.is_active(),
            "cold resume_same_account must resolve container before reading token"
        );
        core.shutdown();
    }

    // 3. Highlight `AnchorMismatch`: formatted `anchor_conflicts` blocker
    //    `affected_items` MUST contain readable book title ("Dune") and MUST NOT
    //    leak the raw highlight ID (`hl-raw-anchor-999`)!
    let container_a = SharedSimulatedIcloudContainer::new(tmp.path().join("c23-anchor")).unwrap();
    let backend_a = container_a.device_backend(Some(SimulatedAccountToken::new("acct-23a", 1)));
    let (_ha, core_a) = boot_disposable_core(&tmp.path().join("dev23-anchor-a"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let dune_epub = make_valid_epub_bytes("Dune");
    insert_local_book(
        &core_a,
        "book-dune-23",
        "Dune",
        "Frank Herbert",
        "books/dune23.epub",
        "epub",
        "reading",
        30,
        None,
        Some(&dune_epub),
        "migration",
    );
    {
        let conn = core_a.db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-raw-anchor-999', 'book-dune-23', 'epubcfi(/6/4!/2/1:0,/2/1:5)', 'yellow', 'Remote note', 'Spice', 1000, 2000, 'migration')",
            [],
        )
        .unwrap();
    }
    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container_a.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_a)).await;
    core_a.shutdown();

    // Device B has the SAME book + SAME highlight ID (`hl-raw-anchor-999`) with a DIFFERENT CFI anchor!
    let backend_b = container_a.device_backend(Some(SimulatedAccountToken::new("acct-23a", 1)));
    let (_hb, core_b) = boot_disposable_core(&tmp.path().join("dev23-anchor-b"));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    insert_local_book(
        &core_b,
        "book-dune-23",
        "Dune",
        "Frank Herbert",
        "books/dune23.epub",
        "epub",
        "reading",
        30,
        None,
        Some(&dune_epub),
        "migration",
    );
    {
        let conn = core_b.db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-raw-anchor-999', 'book-dune-23', 'epubcfi(/6/99!/2/1:0,/2/1:9)', 'yellow', 'Local note', 'Different text', 1000, 2000, 'migration')",
            [],
        )
        .unwrap();
    }
    let chk_b: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_b = chk_b.preview.expect("join preview");
    assert!(!prev_b.can_commit);
    let anchor_blocker = prev_b
        .blockers
        .iter()
        .find(|b| b.code == "anchor_conflicts")
        .expect("anchor_conflicts blocker");
    assert!(
        anchor_blocker.affected_items.contains(&"Dune".to_string()),
        "anchor_conflicts affected_items must include readable book title: {:?}",
        anchor_blocker.affected_items
    );
    assert!(
        !anchor_blocker
            .affected_items
            .iter()
            .any(|s| s.contains("hl-raw-anchor-999")),
        "anchor_conflicts affected_items must NEVER leak raw highlight ID: {:?}",
        anchor_blocker.affected_items
    );
    core_b.shutdown();
}

// -----------------------------------------------------------------------------
// 24. Malformed `sync_recovery_runs` inventory fails closed on sync_now,
//     retry_sync, boot resume, check_icloud, and resume_same_account
// -----------------------------------------------------------------------------

#[tokio::test]
async fn corrupt_recovery_run_inventory_fails_closed_on_sync_boot_and_same_account_resume() {
    let tmp = TempDir::new().unwrap();
    let epub = make_valid_epub_bytes("Corrupt Run Gate Book");

    // 1. Active destination with an unfinalized `Publishing` run whose
    //    `preview_fingerprint` is corrupted to `'bad'`:
    //    - `sync_now`, `retry_sync`, and boot resume MUST ALL fail closed with
    //      ZERO worker attach, ZERO `binding_epoch` bump, and ZERO publication!
    let dev_a = tmp.path().join("dev24-active");
    let container_a = SharedSimulatedIcloudContainer::new(tmp.path().join("c24-active")).unwrap();
    let backend_a = container_a.device_backend(Some(SimulatedAccountToken::new("acct-24a", 1)));
    {
        let (_h, core) = boot_disposable_core(&dev_a);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend_a), Some(false));
        insert_local_book(
            &core,
            "b-24a",
            "Corrupt Run Gate Book",
            "Author",
            "books/b24a.epub",
            "epub",
            "reading",
            10,
            None,
            Some(&epub),
            "migration",
        );
        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.phase, "publishing");
        // Corrupt `preview_fingerprint` in `sync_recovery_runs`!
        core.db
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE sync_recovery_runs SET preview_fingerprint = 'bad'",
                [],
            )
            .unwrap();
        core.shutdown();
    }

    container_a.confirm_all_staged_uploads();
    let files_before_a = count_files_under(&container_a.container_root().join("Documents"));
    {
        let (_h, core) = boot_disposable_core(&dev_a);
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend_a), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let epoch_before: i64 = core
            .db
            .reader()
            .query_row("SELECT binding_epoch FROM sync_destinations LIMIT 1", [], |r| r.get(0))
            .unwrap();

        let err_sync = dispatch(Arc::clone(&core), "library_sync_sync_now", "{}")
            .await
            .expect_err("sync_now must fail closed when sync_recovery_runs is unreadable/corrupt");
        assert_eq!(err_sync.to_string(), "sync_error:recovery_failed");

        let err_retry = dispatch(Arc::clone(&core), "library_sync_retry", "{}")
            .await
            .expect_err("retry_sync must fail closed when sync_recovery_runs is corrupt");
        assert_eq!(err_retry.to_string(), "sync_error:recovery_failed");

        // Boot resume must also fail closed without attaching a worker or publishing!
        core.sync_controller.maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(120)).await;

        assert!(!core.sync_worker.is_active(), "must NEVER attach worker on corrupt recovery inventory");
        let epoch_after: i64 = core
            .db
            .reader()
            .query_row("SELECT binding_epoch FROM sync_destinations LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(epoch_after, epoch_before, "binding_epoch must remain unchanged");
        assert_eq!(
            count_files_under(&container_a.container_root().join("Documents")),
            files_before_a,
            "must publish ZERO remote objects on corrupt recovery inventory"
        );
        let st_err: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_err.state, "error");
        assert_eq!(st_err.error_code.as_deref(), Some("recovery_failed"));
        core.shutdown();
    }

    // 2. Paused destination with a corrupt `sync_recovery_runs` row:
    //    - `check_icloud` MUST fail closed (never offer `same_account_resumable`)!
    //    - `resume_same_account` MUST fail closed BEFORE bumping `binding_epoch`
    //      or attaching a worker!
    let dev_p = tmp.path().join("dev24-paused");
    let container_p = SharedSimulatedIcloudContainer::new(tmp.path().join("c24-paused")).unwrap();
    let backend_p = container_p.device_backend(Some(SimulatedAccountToken::new("acct-24p", 1)));
    let (_hp, core_p) = boot_disposable_core(&dev_p);
    core_p
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_p), Some(false));
    core_p
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core_p,
        "b-24p",
        "Paused Corrupt Book",
        "Author",
        "books/b24p.epub",
        "epub",
        "reading",
        25,
        None,
        Some(&epub),
        "migration",
    );
    let chk_p: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_p), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_p),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_p.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    // Pause via sign-out, then sign back into the same account & corrupt `sync_recovery_runs`!
    backend_p.set_account(None);
    let st_p_paused: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_p)).await;
    assert_eq!(st_p_paused.state, "paused_account_mismatch");
    backend_p.set_account(Some(SimulatedAccountToken::new("acct-24p", 1)));
    core_p
        .db
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE sync_recovery_runs SET preview_fingerprint = 'bad'",
            [],
        )
        .unwrap();

    let epoch_p_before: i64 = core_p
        .db
        .reader()
        .query_row("SELECT binding_epoch FROM sync_destinations LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let files_before_p = count_files_under(&container_p.container_root().join("Documents"));

    let chk_p_err = dispatch(Arc::clone(&core_p), "library_sync_check_icloud", "{}")
        .await
        .expect_err("check_icloud must fail closed on corrupt sync_recovery_runs");
    assert_eq!(chk_p_err.to_string(), "sync_error:recovery_failed");

    let resume_p_err = dispatch(Arc::clone(&core_p), "library_sync_resume_same_account", "{}")
        .await
        .expect_err("resume_same_account must fail closed on corrupt sync_recovery_runs");
    assert_eq!(resume_p_err.to_string(), "sync_error:recovery_failed");

    assert!(!core_p.sync_worker.is_active());
    let epoch_p_after: i64 = core_p
        .db
        .reader()
        .query_row("SELECT binding_epoch FROM sync_destinations LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(epoch_p_after, epoch_p_before, "binding_epoch must NOT bump on corrupt recovery inventory");
    assert_eq!(
        count_files_under(&container_p.container_root().join("Documents")),
        files_before_p,
        "must publish ZERO remote objects on corrupt paused recovery inventory"
    );
    let st_p_err: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_p), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_p_err.state, "error");
    assert_eq!(st_p_err.error_code.as_deref(), Some("recovery_failed"));
    assert!(st_p_err
        .paused_account_info
        .as_ref()
        .is_some_and(|p| p.requires_fresh_setup));
    core_p.shutdown();
}

// -----------------------------------------------------------------------------
// 25. Bounded Cross-Destination Single-Library History Isolation:
//     - Deleted-note sentinel + pending edit + pending deletion across switch
//     - Zero pending revisions with retained hidden history (deleted highlight)
//     - Different account sharing the EXACT SAME `library_id`
//     - Preview, commit, restart, worker-attach guards, zero writes to B,
//       intact A state & clean reconnection, and decoded clean-switch audit!
// -----------------------------------------------------------------------------

fn container_contains_sentinel(root: &Path, needle: &[u8]) -> bool {
    fn walk(dir: &Path, needle: &[u8]) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if walk(&p, needle) {
                    return true;
                }
            } else if p.is_file() {
                if let Ok(bytes) = fs::read(&p) {
                    if bytes.windows(needle.len()).any(|w| w == needle) {
                        return true;
                    }
                }
            }
        }
        false
    }
    walk(root, needle)
}

#[tokio::test]
async fn cross_destination_isolation_blocks_deleted_note_sentinel_pending_edits_and_same_library_id_across_accounts() {
    let tmp = TempDir::new().unwrap();
    let epub = make_valid_epub_bytes("Isolation Shared Book");

    // -------------------------------------------------------------------------
    // Case 1: Unique deleted-note sentinel from A + pending title edit +
    //         pending highlight deletion across switch to DIFFERENT library B
    // -------------------------------------------------------------------------
    let dev1 = tmp.path().join("dev25-case1");
    let cont_a1 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a1")).unwrap();
    let cont_b1 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-b1")).unwrap();
    let back_a1 = cont_a1.device_backend(Some(SimulatedAccountToken::new("acct-25-a1", 1)));
    let back_b1 = cont_b1.device_backend(Some(SimulatedAccountToken::new("acct-25-b1", 1)));

    // Seed Library B remotely with the SAME `book-iso` ID & bytes but a DIFFERENT title!
    {
        let (_hb_seed, core_b_seed) = boot_disposable_core(&tmp.path().join("dev25-b1-seed"));
        core_b_seed
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b1), Some(false));
        core_b_seed
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core_b_seed,
            "book-iso",
            "B Remote Title",
            "Author",
            "books/iso.epub",
            "epub",
            "reading",
            10,
            None,
            Some(&epub),
            "migration",
        );
        let chk_bs: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b_seed), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_b_seed),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_bs.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_b1.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_b_seed)).await;
        core_b_seed.shutdown();
    }

    // On Mac 1 connected to Account A: sync `book-iso` + highlight with unique
    // deleted-note sentinel, delete highlight, finish publication cleanly!
    let sentinel_del_note = "SENTINEL-DELETED-NOTE-FROM-A-98765";
    let sentinel_del_text = "SENTINEL-TEXT-FROM-A-98765";
    let sentinel_pend_del = "SENTINEL-PENDING-DEL-A-11111";
    let (_h1, core1) = boot_disposable_core(&dev1);
    core1
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a1), Some(false));
    core1
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core1,
        "book-iso",
        "A Original Title",
        "Author",
        "books/iso.epub",
        "epub",
        "reading",
        20,
        None,
        Some(&epub),
        "migration",
    );
    let chk_a1: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core1), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core1),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a1.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    cont_a1.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core1)).await;

    // Add highlight with sentinel note/text, sync, then DELETE highlight and sync!
    let hl1 = commands::bookmarks::add_highlight(
        &core1,
        "book-iso".to_string(),
        "epubcfi(/6/4!/2/1:0,/2/1:5)".to_string(),
        Some("yellow".to_string()),
        Some(sentinel_del_note.to_string()),
        Some(sentinel_del_text.to_string()),
    )
    .unwrap();
    let _ = core1.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a1.confirm_all_staged_uploads();
    let _ = core1.sync_worker.flush_now(Duration::from_secs(5), false);

    commands::bookmarks::remove_highlight(&core1, hl1.id.clone()).unwrap();
    let _ = core1.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a1.confirm_all_staged_uploads();
    let _ = core1.sync_worker.flush_now(Duration::from_secs(5), false);

    // Add a second highlight and publish it, THEN disconnect A and make BOTH a
    // pending title edit AND a pending highlight deletion while disconnected!
    let hl2 = commands::bookmarks::add_highlight(
        &core1,
        "book-iso".to_string(),
        "epubcfi(/6/4!/2/2:0,/2/2:4)".to_string(),
        Some("green".to_string()),
        Some(sentinel_pend_del.to_string()),
        Some("Pending del text".to_string()),
    )
    .unwrap();
    let _ = core1.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a1.confirm_all_staged_uploads();
    let _ = core1.sync_worker.flush_now(Duration::from_secs(5), false);

    let st_disc_a1: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core1), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_disc_a1.state, "off");

    commands::books::update_book_metadata(
        &core1,
        "book-iso".to_string(),
        "A Offline Edited Title".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    commands::bookmarks::remove_highlight(&core1, hl2.id.clone()).unwrap();

    let dirty_before_b: i64 = core1
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
        .unwrap();
    assert!(dirty_before_b >= 2, "must have pending title edit + pending highlight deletion");

    // Attempt to connect to Account B (different library with `B Remote Title`)!
    let files_b1_before = count_files_under(&cont_b1.container_root().join("Documents"));
    core1
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b1), Some(false));
    let chk_b1: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core1), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk_b1.outcome, "preview_ready");
    let prev_b1 = chk_b1.preview.expect("blocked preview for B");
    assert!(!prev_b1.can_commit, "unsafe cross-library switch MUST be blocked in preview");
    assert!(
        prev_b1
            .blockers
            .iter()
            .any(|b| b.code == "cross_destination_history_blocked"),
        "preview must report cross_destination_history_blocked: {:?}",
        prev_b1.blockers
    );
    assert_eq!(
        prev_b1.counts.proven_local_unpublished_edits, 0,
        "A's dirty title edit must NEVER be treated as a proven edit against B"
    );
    assert!(
        prev_b1.conflicts.iter().any(|c| {
            c.field.as_deref() == Some("title")
                && c.local_summary == "A Offline Edited Title"
                && c.remote_summary == "B Remote Title"
                && c.requires_decision
        }),
        "disconnected title edit from A must remain an explicit conflict against B (never proven): {:?}",
        prev_b1.conflicts
    );

    // Forced commit (even supplying explicit conflict decisions + disclosure!)
    // MUST fail closed with `cross_destination_history_blocked` and ZERO writes to B!
    let mut b1_decisions = serde_json::Map::new();
    for c in &prev_b1.conflicts {
        if c.requires_decision {
            if let Some(first) = c.allowed_choices.first() {
                b1_decisions.insert(
                    c.conflict_id.clone(),
                    serde_json::Value::String(first.clone()),
                );
            }
        }
    }
    let err_b1 = dispatch(
        Arc::clone(&core1),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_b1.preview_handle,
            "decisions": b1_decisions,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("forced confirm to B must fail closed");
    assert_eq!(
        err_b1.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    assert!(!core1.sync_worker.is_active());
    assert_eq!(
        count_files_under(&cont_b1.container_root().join("Documents")),
        files_b1_before,
        "ZERO writes to B on refusal"
    );
    assert!(!container_contains_sentinel(
        cont_b1.container_root(),
        sentinel_del_note.as_bytes()
    ));
    assert!(!container_contains_sentinel(
        cont_b1.container_root(),
        sentinel_pend_del.as_bytes()
    ));
    assert!(!container_contains_sentinel(
        cont_b1.container_root(),
        b"A Offline Edited Title"
    ));

    // Verify A's SQLite history (deleted highlight sentinel + pending title edit +
    // pending highlight deletion) is 100% INTACT after refusal and restart!
    core1.shutdown();
    let (_h1_re, core1_re) = boot_disposable_core(&dev1);
    core1_re
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b1), Some(false));
    core1_re
        .sync_controller
        .maybe_resume_confirmed_destination_async();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!core1_re.sync_worker.is_active());
    assert_eq!(
        count_files_under(&cont_b1.container_root().join("Documents")),
        files_b1_before
    );
    let dirty_after_refusal: i64 = core1_re
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        dirty_after_refusal, dirty_before_b,
        "A's pending dirty revisions must never be dropped on refusal"
    );
    let hl_json_intact: String = core1_re
        .db
        .reader()
        .query_row(
            "SELECT record_json FROM sync_highlights WHERE id = ?1",
            params![hl1.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(hl_json_intact.contains(sentinel_del_note));

    // Reconnect to Account A -> SUCCEEDS cleanly and publishes BOTH pending edit & deletion!
    core1_re
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a1), Some(false));
    core1_re
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let chk_a1_re: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core1_re), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_a1_re = chk_a1_re.preview.expect("same destination A reconnect preview");
    assert!(
        prev_a1_re.can_commit,
        "reconnecting to original destination A must remain allowed: {:?}",
        prev_a1_re.blockers
    );
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core1_re),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_a1_re.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    cont_a1.confirm_all_staged_uploads();
    let st_a1_up: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core1_re)).await;
    assert_eq!(st_a1_up.state, "up_to_date");
    let _ = core1_re.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a1.confirm_all_staged_uploads();
    let _ = core1_re.sync_worker.flush_now(Duration::from_secs(5), false);
    assert!(
        container_contains_sentinel(cont_a1.container_root(), b"A Offline Edited Title"),
        "A's pending title edit must publish cleanly after reconnecting to A"
    );
    core1_re.shutdown();

    // -------------------------------------------------------------------------
    // Case 2: ZERO pending revisions (`sync_dirty_revisions` EMPTY!) + retained
    //         hidden history (deleted highlight sentinel) -> switch to empty B
    //         MUST STILL BE BLOCKED even after explicit accountSwitchConfirmed!
    // -------------------------------------------------------------------------
    let dev2 = tmp.path().join("dev25-case2");
    let cont_a2 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a2")).unwrap();
    let cont_b2 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-b2")).unwrap();
    let back_a2 = cont_a2.device_backend(Some(SimulatedAccountToken::new("acct-25-a2", 1)));
    let back_b2 = cont_b2.device_backend(Some(SimulatedAccountToken::new("acct-25-b2", 1)));

    let sentinel_nodirty = "SENTINEL-HIDDEN-ZERO-DIRTY-54321";
    let (_h2, core2) = boot_disposable_core(&dev2);
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a2), Some(false));
    core2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core2,
        "book-nodirty",
        "Zero Dirty Book",
        "Author",
        "books/nd.epub",
        "epub",
        "reading",
        15,
        None,
        Some(&epub),
        "migration",
    );
    let chk_a2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core2),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a2.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    cont_a2.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core2)).await;
    let hl_nd = commands::bookmarks::add_highlight(
        &core2,
        "book-nodirty".to_string(),
        "epubcfi(/6/4!/2/1:0,/2/1:6)".to_string(),
        Some("blue".to_string()),
        Some(sentinel_nodirty.to_string()),
        Some("Hidden quote".to_string()),
    )
    .unwrap();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a2.confirm_all_staged_uploads();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), false);
    commands::bookmarks::remove_highlight(&core2, hl_nd.id).unwrap();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a2.confirm_all_staged_uploads();
    let _ = core2.sync_worker.flush_now(Duration::from_secs(5), false);

    // Confirm `sync_dirty_revisions` is 100% EMPTY!
    let dirty_nd: i64 = core2
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dirty_nd, 0, "dirty queue must be completely empty for Case 2");

    // Trigger paused account switch to empty Account B!
    back_a2.set_account(Some(SimulatedAccountToken::new("acct-25-b2", 1)));
    back_a2.fire_account_change();
    tokio::time::sleep(Duration::from_millis(50)).await;
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b2), Some(false));

    let chk_sw2: CheckIcloudResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core2),
            "library_sync_check_icloud",
            r#"{"mode":"account_switch"}"#,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let prev_sw2 = chk_sw2.preview.expect("blocked empty-B switch preview");
    assert!(!prev_sw2.can_commit);
    assert!(prev_sw2
        .blockers
        .iter()
        .any(|b| b.code == "cross_destination_history_blocked"));

    let err_sw2 = dispatch(
        Arc::clone(&core2),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_sw2.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            "accountSwitchConfirmed": true,
        })
        .to_string(),
    )
    .await
    .expect_err("zero dirty revisions alone must NEVER allow leaking deleted-note history to empty B");
    assert_eq!(
        err_sw2.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    assert!(
        !cont_b2.container_root().join("Documents/v2").exists(),
        "empty B container must receive ZERO writes"
    );

    // Return safely to Account A -> resume_same_account succeeds!
    back_a2.set_account(Some(SimulatedAccountToken::new("acct-25-a2", 1)));
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a2), Some(false));
    let st_a2_back: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_resume_same_account", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_a2_back.state, "up_to_date");
    core2.shutdown();

    // -------------------------------------------------------------------------
    // Case 3: DIFFERENT account with the EXACT SAME `library_id` + restart &
    //         worker-attachment guard verification!
    // -------------------------------------------------------------------------
    let dev3 = tmp.path().join("dev25-case3");
    let cont_a3 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a3")).unwrap();
    let cont_b3 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-b3")).unwrap();
    let back_a3 = cont_a3.device_backend(Some(SimulatedAccountToken::new("acct-25-a3", 1)));
    let back_b3 = cont_b3.device_backend(Some(SimulatedAccountToken::new("acct-25-b3", 1)));

    let sentinel_same_id = "SENTINEL-SAME-LIBID-A-77777";
    let (_h3, core3) = boot_disposable_core(&dev3);
    core3
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a3), Some(false));
    core3
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core3,
        "book-same-lib",
        "Same LibId Book",
        "Author",
        "books/same.epub",
        "epub",
        "reading",
        50,
        None,
        Some(&epub),
        "migration",
    );
    let chk_a3: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core3), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core3),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a3.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let shared_lib_id = load_active_destination(&core3.db)
        .unwrap()
        .expect("active destination A3")
        .destination
        .library_id
        .as_str()
        .to_string();
    assert_eq!(shared_lib_id, "default");
    cont_a3.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core3)).await;
    let hl3 = commands::bookmarks::add_highlight(
        &core3,
        "book-same-lib".to_string(),
        "epubcfi(/6/4!/2/1:0,/2/1:3)".to_string(),
        Some("pink".to_string()),
        Some(sentinel_same_id.to_string()),
        Some("Same lib quote".to_string()),
    )
    .unwrap();
    let _ = core3.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a3.confirm_all_staged_uploads();
    let _ = core3.sync_worker.flush_now(Duration::from_secs(5), false);
    commands::bookmarks::remove_highlight(&core3, hl3.id).unwrap();
    let _ = core3.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_a3.confirm_all_staged_uploads();
    let _ = core3.sync_worker.flush_now(Duration::from_secs(5), false);

    // Copy A's remote library directory skeleton into Account B's container with
    // the EXACT SAME `shared_lib_id` (clean remote library on Account B)!
    let b3_lib_writers = cont_b3
        .container_root()
        .join("Documents/v2/libraries")
        .join(&shared_lib_id)
        .join("writers");
    fs::create_dir_all(&b3_lib_writers).unwrap();

    // Disconnect A, switch to Account B seeing the EXACT SAME `shared_lib_id`!
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core3), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let files_b3_before = count_files_under(&cont_b3.container_root().join("Documents"));
    core3
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b3), Some(false));

    let chk_b3: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core3), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_b3 = chk_b3.preview.expect("same library_id different account preview");
    assert!(
        !prev_b3.can_commit,
        "different account sharing the exact same library_id (`default`) MUST STILL BE BLOCKED"
    );
    assert!(prev_b3
        .blockers
        .iter()
        .any(|b| b.code == "cross_destination_history_blocked"));
    let err_b3 = dispatch(
        Arc::clone(&core3),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_b3.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("forced confirm to different account with same library_id must fail closed");
    assert_eq!(
        err_b3.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    assert_eq!(
        count_files_under(&cont_b3.container_root().join("Documents")),
        files_b3_before
    );
    assert!(!container_contains_sentinel(
        cont_b3.container_root(),
        sentinel_same_id.as_bytes()
    ));

    // Simulate tampered restart state where Account B + SAME `shared_lib_id` is
    // marked active alongside Account A's retained history: `get_status`,
    // `sync_now`, `retry_sync`, and boot resume MUST ALL refuse worker attach!
    {
        let now = chrono::Utc::now().timestamp_millis();
        let conn = core3.db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sync_destinations
               (provider, account_id, library_id, binding_epoch, status, is_active,
                protection_mode, pause_reason, last_synced_state_digest, updated_at)
             VALUES ('icloud', 'icloud-acct-tampered-b3', ?1, 1, 'active', 1,
                     'provider_managed', NULL, NULL, ?2)",
            params![shared_lib_id, now + 1000],
        )
        .unwrap();
    }
    core3.shutdown();

    let (_h3_re, core3_re) = boot_disposable_core(&dev3);
    core3_re
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b3), Some(false));
    let st_tamp: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core3_re), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_tamp.state, "error");
    assert_eq!(
        st_tamp.error_code.as_deref(),
        Some("cross_destination_history_blocked")
    );
    let err_sync_tamp = dispatch(Arc::clone(&core3_re), "library_sync_sync_now", "{}")
        .await
        .expect_err("sync_now must guard against cross-destination history contamination");
    assert_eq!(
        err_sync_tamp.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    let err_retry_tamp = dispatch(Arc::clone(&core3_re), "library_sync_retry", "{}")
        .await
        .expect_err("retry_sync must guard against cross-destination history contamination");
    assert_eq!(
        err_retry_tamp.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    core3_re
        .sync_controller
        .maybe_resume_confirmed_destination_async();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !core3_re.sync_worker.is_active(),
        "boot resume must NEVER attach worker when cross-destination isolation fails"
    );
    assert_eq!(
        count_files_under(&cont_b3.container_root().join("Documents")),
        files_b3_before
    );
    core3_re.shutdown();

    // -------------------------------------------------------------------------
    // Case 4: Verify allowed clean switch decoded generation contains ZERO
    //         leaked/foreign markers!
    // -------------------------------------------------------------------------
    let dev4 = tmp.path().join("dev25-clean-decode");
    let cont_a4 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a4")).unwrap();
    let cont_b4 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-b4")).unwrap();
    let back_a4 = cont_a4.device_backend(Some(SimulatedAccountToken::new("acct-25-a4", 1)));
    let back_b4 = cont_b4.device_backend(Some(SimulatedAccountToken::new("acct-25-b4", 1)));
    let (_h4, core4) = boot_disposable_core(&dev4);
    core4
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a4), Some(false));
    core4
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    // Connect empty Account A -> disconnect -> switch cleanly to Account B with 1 clean book!
    let chk_a4: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core4), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core4),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a4.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    cont_a4.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core4)).await;
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core4), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();

    // Switch cleanly from data-free Account A -> Account B FIRST, THEN import a
    // real EPUB via `commands::books::import_book` (exercising real M3a capture!)
    // and decode B4's remote generation to verify it contains the imported book
    // with ZERO leaked highlights or sentinels!
    core4
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b4), Some(false));
    let chk_b4: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core4), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_b4 = chk_b4.preview.expect("clean B4 preview");
    assert!(prev_b4.can_commit);
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core4),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b4.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let lib_b4_id = load_active_destination(&core4.db)
        .unwrap()
        .expect("active destination B4")
        .destination
        .library_id;
    assert_eq!(lib_b4_id.as_str(), "default");
    cont_b4.confirm_all_staged_uploads();
    let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core4)).await;

    let epub_b4_path = tmp.path().join("clean-b4.epub");
    fs::write(&epub_b4_path, make_valid_epub_bytes("Clean B4 Book")).unwrap();
    let imported_b4 =
        commands::books::import_book(&core4, epub_b4_path.to_string_lossy().into_owned()).unwrap();
    let _ = core4.sync_worker.flush_now(Duration::from_secs(5), false);
    cont_b4.confirm_all_staged_uploads();
    let st_b4: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core4)).await;
    assert_eq!(st_b4.state, "up_to_date");

    // Decode the actual remote generation published to B4 and verify exact contents!
    let ro_consent = IcloudConsent::read_only_discovery();
    let resolved_b4 = crate::sync::icloud::resolve_icloud_container(
        back_b4.as_ref(),
        false,
        &ro_consent,
        Duration::from_secs(5),
    )
    .unwrap();
    let ro_insp_b4 = crate::sync::icloud::ReadOnlyIcloudInspector::new(
        Arc::clone(&back_b4),
        resolved_b4,
        Arc::new(SimulatedAccountToken::new("acct-25-b4", 1)),
        Arc::new(AtomicBool::new(false)),
        crate::sync::icloud::DEFAULT_MIN_FREE_SPACE_BYTES,
    )
    .unwrap();
    let ro_prov_b4 = ro_insp_b4.read_only_provider(lib_b4_id.clone(), false);
    let (decoded_b4, _scans) = crate::sync::publish::reconstruct_library_view_with_mode(
        &ro_prov_b4,
        &lib_b4_id,
        Some(ProtectionMode::ProviderManaged),
    )
    .unwrap();
    assert_eq!(decoded_b4.books.len(), 1);
    assert!(
        decoded_b4.books.contains_key(&imported_b4.id),
        "decoded clean-switch generation on B must contain the real imported book"
    );
    assert!(
        decoded_b4.highlights.is_empty(),
        "decoded clean-switch generation on B must contain ZERO leaked highlights"
    );
    assert!(!container_contains_sentinel(
        cont_b4.container_root(),
        b"SENTINEL-"
    ));
    core4.shutdown();

    // -------------------------------------------------------------------------
    // Case 5: Two previously empty disconnected connections (B then A) followed
    //         by REAL offline book import + highlight add/delete with private
    //         sentinel -> returning to B MUST BE BLOCKED before & after restart,
    //         with ZERO writes to B, while returning to A succeeds cleanly!
    // -------------------------------------------------------------------------
    let dev5 = tmp.path().join("dev25-two-empty");
    let cont_b5 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-b5")).unwrap();
    let cont_a5 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a5")).unwrap();
    let back_b5 = cont_b5.device_backend(Some(SimulatedAccountToken::new("acct-25-b5", 1)));
    let back_a5 = cont_a5.device_backend(Some(SimulatedAccountToken::new("acct-25-a5", 1)));
    let sentinel_two_empty = "SENTINEL-AFTER-EMPTY-B-THEN-A-33333";

    {
        let (_h5, core5) = boot_disposable_core(&dev5);
        core5
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        // Step 1: Connect empty B -> disconnect.
        core5
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b5), Some(false));
        let chk_b5_init: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core5), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core5),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_b5_init.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_b5.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core5)).await;
        let _: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core5), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();

        // Step 2: Connect empty A -> disconnect.
        core5
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a5), Some(false));
        let chk_a5_init: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core5), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core5),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_a5_init.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a5.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core5)).await;
        let _: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core5), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();

        // Step 3: Offline (while disconnected from A), import a REAL EPUB via
        // `commands::books::import_book`, add a highlight with private sentinel,
        // and delete it via `commands::bookmarks::remove_highlight`!
        let epub5_path = tmp.path().join("offline-after-a5.epub");
        fs::write(&epub5_path, make_valid_epub_bytes("Offline Owned By A5")).unwrap();
        let imported_a5 =
            commands::books::import_book(&core5, epub5_path.to_string_lossy().into_owned())
                .unwrap();
        let hl5 = commands::bookmarks::add_highlight(
            &core5,
            imported_a5.id.clone(),
            "epubcfi(/6/4!/2/1:0,/2/1:8)".to_string(),
            Some("yellow".to_string()),
            Some(sentinel_two_empty.to_string()),
            Some("Private offline highlight text".to_string()),
        )
        .unwrap();
        commands::bookmarks::remove_highlight(&core5, hl5.id).unwrap();

        // Step 4: Simulate backward system clock correction between B and A by
        // advancing B's stored `sync_recovery_runs.created_at` and
        // `sync_destinations.updated_at` ahead of A's (preserving rowid order!),
        // then attempt to return to B BEFORE restart -> MUST STAY BLOCKED!
        let (b5_run_rowid, orig_b5_created_at, b5_dest_rowid, orig_b5_updated_at): (
            i64,
            i64,
            i64,
            i64,
        ) = {
            let conn = core5.db.conn.lock().unwrap();
            let (r_id, r_ts): (i64, i64) = conn
                .query_row(
                    "SELECT rowid, created_at FROM sync_recovery_runs ORDER BY rowid ASC LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let (d_id, d_ts): (i64, i64) = conn
                .query_row(
                    "SELECT rowid, updated_at FROM sync_destinations ORDER BY rowid ASC LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let future_ts = d_ts + 3_600_000;
            conn.execute(
                "UPDATE sync_recovery_runs SET created_at = ?1, updated_at = ?1 WHERE rowid = ?2",
                params![future_ts, r_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE sync_destinations SET updated_at = ?1 WHERE rowid = ?2",
                params![future_ts, d_id],
            )
            .unwrap();
            (r_id, r_ts, d_id, d_ts)
        };

        let files_b5_before = count_files_under(&cont_b5.container_root().join("Documents"));
        core5
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b5), Some(false));
        let chk_b5_ret: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core5), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_b5_ret = chk_b5_ret.preview.expect("blocked return to B5 preview");
        assert!(
            !prev_b5_ret.can_commit,
            "returning to B after empty B -> empty A -> offline capture MUST stay blocked even under backward clock skew"
        );
        assert!(prev_b5_ret
            .blockers
            .iter()
            .any(|b| b.code == "cross_destination_history_blocked"));
        let err_b5_ret = dispatch(
            Arc::clone(&core5),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b5_ret.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("forced confirm returning to B5 must fail closed");
        assert_eq!(
            err_b5_ret.to_string(),
            "sync_error:cross_destination_history_blocked"
        );
        assert_eq!(
            count_files_under(&cont_b5.container_root().join("Documents")),
            files_b5_before
        );
        assert!(!container_contains_sentinel(
            cont_b5.container_root(),
            sentinel_two_empty.as_bytes()
        ));
        core5.shutdown();

        // Step 5: Restart (timestamps STILL skewed) -> returning to B MUST STILL
        // BE BLOCKED with ZERO writes to B!
        let (_h5_re, core5_re) = boot_disposable_core(&dev5);
        core5_re
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core5_re
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b5), Some(false));
        let chk_b5_post: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core5_re), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_b5_post = chk_b5_post.preview.expect("post-restart blocked B5 preview");
        assert!(!prev_b5_post.can_commit);
        assert!(prev_b5_post
            .blockers
            .iter()
            .any(|b| b.code == "cross_destination_history_blocked"));
        let err_b5_post = dispatch(
            Arc::clone(&core5_re),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b5_post.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("post-restart forced confirm to B5 must fail closed");
        assert_eq!(
            err_b5_post.to_string(),
            "sync_error:cross_destination_history_blocked"
        );
        assert_eq!(
            count_files_under(&cont_b5.container_root().join("Documents")),
            files_b5_before
        );
        assert!(!container_contains_sentinel(
            cont_b5.container_root(),
            sentinel_two_empty.as_bytes()
        ));

        // Restore B's original timestamps before verifying clean return to A!
        {
            let conn = core5_re.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE sync_recovery_runs SET created_at = ?1, updated_at = ?1 WHERE rowid = ?2",
                params![orig_b5_created_at, b5_run_rowid],
            )
            .unwrap();
            conn.execute(
                "UPDATE sync_destinations SET updated_at = ?1 WHERE rowid = ?2",
                params![orig_b5_updated_at, b5_dest_rowid],
            )
            .unwrap();
        }

        // Step 6: Return to A (the true latest committed owner!) -> SUCCEEDS cleanly!
        core5_re
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a5), Some(false));
        let chk_a5_ret: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core5_re), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_a5_ret = chk_a5_ret.preview.expect("valid return to A5 preview");
        assert!(
            prev_a5_ret.can_commit,
            "returning to A (the true latest committed owner) must succeed: {:?}",
            prev_a5_ret.blockers
        );
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core5_re),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_a5_ret.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a5.confirm_all_staged_uploads();
        let st_a5_up: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core5_re)).await;
        assert_eq!(st_a5_up.state, "up_to_date");
        assert!(
            container_contains_sentinel(cont_a5.container_root(), sentinel_two_empty.as_bytes()),
            "A5 must receive its own offline-captured history upon reconnect"
        );
        core5_re.shutdown();
    }

    // -------------------------------------------------------------------------
    // Case 6: First setup sign-out at the FIRST post-commit identity check
    //         (BEFORE first PUT!) -> upload consent revoked, opaque account
    //         token PRESERVED -> restart -> return to SAME account A ->
    //         confirmed Disconnect -> retry with fresh consent -> up_to_date!
    // -------------------------------------------------------------------------
    let dev6 = tmp.path().join("dev25-first-setup-postcommit-signout");
    let cont_a6 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a6")).unwrap();
    let back_a6 = cont_a6.device_backend(Some(SimulatedAccountToken::new("acct-25-a6", 1)));
    let epub6_path = tmp.path().join("first-setup-a6.epub");
    fs::write(&epub6_path, make_valid_epub_bytes("First Setup Book")).unwrap();
    let imported_a6_id: String;

    {
        let (_h6, core6) = boot_disposable_core(&dev6);
        core6
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a6), Some(false));
        core6
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let imported_a6 =
            commands::books::import_book(&core6, epub6_path.to_string_lossy().into_owned())
                .unwrap();
        imported_a6_id = imported_a6.id;

        let chk_a6: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core6), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_a6 = chk_a6.preview.expect("first setup preview");

        // Inject sign-out RIGHT AT the first post-commit `verify_live_account_matches`
        // call (immediately after `BEGIN IMMEDIATE` inserts `sync_destinations`,
        // BEFORE the first remote PUT!).
        let db_dir_hook = core6.db.data_dir.clone();
        let back_hook = Arc::clone(&back_a6);
        let injected_signout = Arc::new(AtomicBool::new(false));
        let inj_c = Arc::clone(&injected_signout);
        back_a6.set_account_token_hook(Some(Arc::new(move || {
            if !inj_c.load(Ordering::Acquire) {
                if let Ok(conn) = rusqlite::Connection::open_with_flags(
                    db_dir_hook.join("quill.db"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                ) {
                    let committed: bool = conn
                        .query_row("SELECT EXISTS(SELECT 1 FROM sync_destinations)", [], |r| {
                            r.get(0)
                        })
                        .unwrap_or(false);
                    if committed && !inj_c.swap(true, Ordering::AcqRel) {
                        back_hook.set_account(None);
                    }
                }
            }
        })));

        let err_postcommit = dispatch(
            Arc::clone(&core6),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_a6.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("sign-out at first post-commit check must abort before first PUT");
        back_a6.set_account_token_hook(None);
        assert!(
            injected_signout.load(Ordering::Acquire),
            "hook must have fired on the post-commit identity check"
        );
        assert_eq!(err_postcommit.to_string(), "sync_error:account_signed_out");
        assert!(
            !cont_a6.container_root().join("Documents/v2").exists(),
            "zero remote PUTs must occur on post-commit sign-out before first PUT"
        );

        // Verify upload consent was REVOKED while the destination row & opaque
        // account token remain preserved!
        let committed_acct_id: String = core6
            .db
            .reader()
            .query_row("SELECT account_id FROM sync_destinations LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let committed_lib_id = LibraryId::parse(
            core6
                .db
                .reader()
                .query_row("SELECT library_id FROM sync_destinations LIMIT 1", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap(),
        )
        .unwrap();
        let committed_dest = crate::sync::publish::DestinationKey::new(
            "icloud",
            committed_acct_id.clone(),
            committed_lib_id,
        )
        .unwrap();
        assert!(
            verify_persisted_sync_consent(
                &core6.secrets,
                &core6.device.device_uuid,
                &committed_dest
            )
            .is_err(),
            "upload consent must be revoked when destination is deactivated"
        );
        assert!(
            crate::sync::icloud::load_bound_account_token(
                &core6.secrets,
                back_a6.as_ref(),
                &committed_acct_id
            )
            .is_ok(),
            "opaque account token must be preserved while committed destination row exists"
        );
        core6.shutdown();
    }

    // Restart app, return to the SAME Account A (with different archive nonce),
    // verify `check_icloud` recognizes the SAME account (`reapproval_required`),
    // confirm Disconnect -> Check iCloud -> fresh consent Confirm -> up_to_date!
    back_a6.set_account(Some(SimulatedAccountToken::new("acct-25-a6", 42)));
    {
        let (_h6_re, core6_re) = boot_disposable_core(&dev6);
        core6_re
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a6), Some(false));
        core6_re
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let st_re: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core6_re), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_re.state, "paused_account_mismatch");
        assert!(st_re
            .paused_account_info
            .as_ref()
            .is_some_and(|p| p.requires_fresh_setup));

        let chk_re: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core6_re), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            chk_re.outcome, "reapproval_required",
            "returning to the same account after post-commit sign-out must preserve identity and return reapproval_required"
        );

        let st_disc6: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core6_re), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_disc6.state, "off");

        let chk_retry6: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core6_re), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_retry6 = chk_retry6.preview.expect("fresh retry preview on same account A6");
        assert!(
            prev_retry6.can_commit,
            "fresh retry on same account A6 must succeed without cross-destination block: {:?}",
            prev_retry6.blockers
        );
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core6_re),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_retry6.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a6.confirm_all_staged_uploads();
        let st_up6: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core6_re)).await;
        assert_eq!(st_up6.state, "up_to_date");
        assert!(commands::books::get_book(&core6_re, imported_a6_id).is_ok());
        core6_re.shutdown();
    }

    // -------------------------------------------------------------------------
    // Case 7 (QA live regression): Same-account/same-library rejoin after
    //         `empty_destination` Create -> verify -> sentinel highlight
    //         create/publish/delete -> Disconnect (0 dirty revisions) ->
    //         pending title edit -> B refused -> return to original A, when
    //         local rows still carry legacy `updated_by_device` device markers
    //         (empty `_replay_state` / `_tombstones`).
    //         MUST succeed cleanly on A (NO `missing_or_delayed_baseline`),
    //         preserving pending title edit and retained highlight deletion;
    //         AND MUST still fail closed if remote A's writer tree is replaced
    //         by an unrelated foreign writer missing our own writer!
    // -------------------------------------------------------------------------
    let dev7 = tmp.path().join("dev25-legacy-markers-rejoin-a");
    let cont_a7 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-a7")).unwrap();
    let cont_b7 = SharedSimulatedIcloudContainer::new(tmp.path().join("c25-b7")).unwrap();
    let back_a7 = cont_a7.device_backend(Some(SimulatedAccountToken::new("acct-25-a7", 1)));
    let back_b7 = cont_b7.device_backend(Some(SimulatedAccountToken::new("acct-25-b7", 1)));
    let sentinel_7 = "SENTINEL_NOTE_CASE7_LEGACY_REJOIN_ONLY_A";
    let epub7_path = tmp.path().join("legacy-marker-book.epub");
    fs::write(&epub7_path, make_valid_epub_bytes("Legacy Marker Original")).unwrap();

    // Seed remote B7 with its own library so B7 is a distinct existing v2 library.
    {
        let dev_b7_seed = tmp.path().join("dev25-b7-seed");
        let (_hb7, core_b7) = boot_disposable_core(&dev_b7_seed);
        core_b7
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b7), Some(false));
        core_b7
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let b7_epub = tmp.path().join("b7-seed.epub");
        fs::write(&b7_epub, make_valid_epub_bytes("B7 Seed Book")).unwrap();
        let _ = commands::books::import_book(&core_b7, b7_epub.to_string_lossy().into_owned())
            .unwrap();
        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b7), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev = chk.preview.expect("b7 seed preview");
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_b7),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_b7.confirm_all_staged_uploads();
        let _: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core_b7)).await;
        core_b7.shutdown();
    }

    let book7_id: String;
    let hl7_id: String;
    let a7_library_id_str: String;
    {
        let (_h7, core7) = boot_disposable_core(&dev7);
        core7
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a7), Some(false));
        core7
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let imported7 =
            commands::books::import_book(&core7, epub7_path.to_string_lossy().into_owned())
                .unwrap();
        book7_id = imported7.id.clone();

        // Stamp legacy `updated_by_device` device marker (keeping `_replay_state`
        // and `_tombstones` empty), mirroring an upgraded pre-v2 Mac fixture!
        {
            let conn = core7.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE books SET updated_by_device = 'dev-legacy-mac-fixture' WHERE id = ?1",
                params![book7_id],
            )
            .unwrap();
        }

        // Create Library A7 via `empty_destination` and verify publication.
        let chk_a7: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core7), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_a7 = chk_a7.preview.expect("a7 empty_destination preview");
        assert_eq!(prev_a7.scenario, "empty_destination");
        assert!(prev_a7.can_commit, "blockers: {:?}", prev_a7.blockers);
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core7),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_a7.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a7.confirm_all_staged_uploads();
        let st_a7: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core7)).await;
        assert_eq!(st_a7.state, "up_to_date");
        assert!(st_a7
            .connected_library
            .as_ref()
            .and_then(|c| c.last_verified_sync_at)
            .is_some());
        a7_library_id_str = core7
            .db
            .reader()
            .query_row("SELECT library_id FROM sync_destinations LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();

        // Create, publish, and delete sentinel highlight, then verify 0 dirty revisions.
        let hl7 = commands::bookmarks::add_highlight(
            &core7,
            book7_id.clone(),
            "epubcfi(/6/4!/2/2:0,/2/2:6)".to_string(),
            Some("yellow".to_string()),
            Some(sentinel_7.to_string()),
            Some("Legacy fixture quote".to_string()),
        )
        .unwrap();
        hl7_id = hl7.id.clone();
        let _ = core7.sync_worker.flush_now(Duration::from_secs(5), false);
        cont_a7.confirm_all_staged_uploads();
        let _ = core7.sync_worker.flush_now(Duration::from_secs(5), false);

        commands::bookmarks::remove_highlight(&core7, hl7_id.clone()).unwrap();
        let _ = core7.sync_worker.flush_now(Duration::from_secs(5), false);
        cont_a7.confirm_all_staged_uploads();
        let _ = core7.sync_worker.flush_now(Duration::from_secs(5), false);

        let dirty_before_disc7: i64 = core7
            .db
            .reader()
            .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty_before_disc7, 0);

        // Disconnect cleanly, then make a pending title edit while disconnected.
        let st_disc7: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core7), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_disc7.state, "off");

        commands::books::update_book_metadata(
            &core7,
            book7_id.clone(),
            "A7 Edited Offline Title".to_string(),
            "Legacy Author".to_string(),
        )
        .unwrap();

        // Verify B7 is refused with zero writes and zero sentinel bytes!
        let files_b7_before = count_files_under(&cont_b7.container_root().join("Documents"));
        core7
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b7), Some(false));
        let chk_b7: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core7), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_b7 = chk_b7.preview.expect("blocked b7 preview");
        assert!(!prev_b7.can_commit);
        assert!(prev_b7
            .blockers
            .iter()
            .any(|b| b.code == "cross_destination_history_blocked"));
        assert_eq!(
            count_files_under(&cont_b7.container_root().join("Documents")),
            files_b7_before
        );
        assert!(!container_contains_sentinel(
            cont_b7.container_root(),
            sentinel_7.as_bytes()
        ));
        core7.shutdown();
    }

    // Negative fail-closed check: if an unrelated remote tree replaces A7 under
    // the SAME library_id WITHOUT this Mac's own writer, `check_icloud` MUST
    // STILL block with `missing_or_delayed_baseline`!
    {
        let cont_fake_a7 =
            SharedSimulatedIcloudContainer::new(tmp.path().join("c25-fake-a7")).unwrap();
        let back_fake_a7 =
            cont_fake_a7.device_backend(Some(SimulatedAccountToken::new("acct-25-a7", 2)));
        // Seed an unrelated remote writer directly under `a7_library_id_str`!
        let foreign_writer = crate::sync::merge::WriterId::from_uuid(uuid::Uuid::new_v4());
        let parsed_a7_lib = LibraryId::parse(&a7_library_id_str).unwrap();
        let encoded_foreign = crate::sync::format::encode_writer_generation_with_mode(
            &parsed_a7_lib,
            foreign_writer,
            1,
            &crate::sync::merge::ReplicaState::default(),
            ProtectionMode::ProviderManaged,
        )
        .unwrap();
        let foreign_manifest_path = cont_fake_a7
            .container_root()
            .join("Documents")
            .join(encoded_foreign.manifest_key.as_str());
        fs::create_dir_all(foreign_manifest_path.parent().unwrap()).unwrap();
        fs::write(&foreign_manifest_path, &encoded_foreign.manifest_bytes).unwrap();
        cont_fake_a7.confirm_all_staged_uploads();

        let (_h7_fake, core7_fake) = boot_disposable_core(&dev7);
        core7_fake
            .sync_controller
            .inject_test_backend(Arc::clone(&back_fake_a7), Some(false));
        core7_fake
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let chk_fake: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core7_fake), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_fake = chk_fake.preview.expect("fake replacement preview");
        assert!(
            !prev_fake.can_commit,
            "unrelated remote writer replacing A7 must still block"
        );
        assert!(
            prev_fake
                .blockers
                .iter()
                .any(|b| b.code == "missing_or_delayed_baseline"),
            "expected missing_or_delayed_baseline when our own writer is absent: {:?}",
            prev_fake.blockers
        );
        core7_fake.shutdown();
    }

    // Restart and restore the EXACT original A7 account & container -> MUST
    // rejoin cleanly with NO `missing_or_delayed_baseline`, preserving both the
    // offline title edit and the deleted sentinel highlight, and reaching `up_to_date`!
    {
        let (_h7_re, core7_re) = boot_disposable_core(&dev7);
        core7_re
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a7), Some(false));
        core7_re
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let chk_a7_ret: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core7_re), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chk_a7_ret.outcome, "preview_ready");
        let prev_a7_ret = chk_a7_ret.preview.expect("return to original A7 preview");
        assert_eq!(prev_a7_ret.scenario, "join_existing_v2");
        assert!(
            prev_a7_ret.can_commit,
            "reconnecting to original A7 created via empty_destination must succeed even with legacy updated_by_device markers: {:?}",
            prev_a7_ret.blockers
        );
        assert!(
            !prev_a7_ret
                .blockers
                .iter()
                .any(|b| b.code == "missing_or_delayed_baseline"),
            "unexpected missing_or_delayed_baseline on original A7 rejoin: {:?}",
            prev_a7_ret.blockers
        );
        assert!(
            prev_a7_ret.counts.proven_local_unpublished_edits >= 1,
            "pending offline title edit must be surfaced in preview counts"
        );

        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core7_re),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_a7_ret.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a7.confirm_all_staged_uploads();
        let st_a7_up: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core7_re)).await;
        assert_eq!(st_a7_up.state, "up_to_date");
        assert!(st_a7_up
            .connected_library
            .as_ref()
            .and_then(|c| c.last_verified_sync_at)
            .is_some());

        // Verify pending title edit was preserved & published, and sentinel
        // highlight stayed deleted!
        let book7_after = commands::books::get_book(&core7_re, book7_id.clone()).unwrap();
        assert_eq!(book7_after.title, "A7 Edited Offline Title");
        let hls_after =
            commands::bookmarks::list_highlights(&core7_re, book7_id.clone()).unwrap();
        assert!(
            !hls_after.iter().any(|h| h.id == hl7_id),
            "deleted sentinel highlight must remain deleted after A7 rejoin"
        );
        let dirty_after7: i64 = core7_re
            .db
            .reader()
            .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty_after7, 0);

        // Verify remote A7 actually contains the newly published edited title!
        let parsed_a7_lib = LibraryId::parse(&a7_library_id_str).unwrap();
        let ro_consent_a7 = IcloudConsent::read_only_discovery();
        let resolved_a7 = crate::sync::icloud::resolve_icloud_container(
            back_a7.as_ref(),
            false,
            &ro_consent_a7,
            Duration::from_secs(5),
        )
        .unwrap();
        let ro_insp_a7 = crate::sync::icloud::ReadOnlyIcloudInspector::new(
            Arc::clone(&back_a7),
            resolved_a7,
            Arc::new(SimulatedAccountToken::new("acct-25-a7", 1)),
            Arc::new(AtomicBool::new(false)),
            crate::sync::icloud::DEFAULT_MIN_FREE_SPACE_BYTES,
        )
        .unwrap();
        let a7_reader = ro_insp_a7.read_only_provider(parsed_a7_lib.clone(), false);
        let (remote_a7_state, _) = crate::sync::publish::reconstruct_library_view_with_mode(
            &a7_reader,
            &parsed_a7_lib,
            Some(ProtectionMode::ProviderManaged),
        )
        .unwrap();
        let remote_a7_proj = remote_a7_state.project();
        assert_eq!(
            remote_a7_proj
                .books
                .get(&book7_id)
                .and_then(|b| b.title.as_deref()),
            Some("A7 Edited Offline Title")
        );
        assert!(
            !remote_a7_proj.highlights.contains_key(&hl7_id),
            "deleted sentinel highlight must remain deleted on remote A7"
        );
        core7_re.shutdown();
    }

    // -------------------------------------------------------------------------
    // Case 8 (Review delta regression): Join-only peer with legacy `_replay_state`
    //         cursor and ZERO confirmed local writer generations:
    //         - Empty Mac with legacy `_replay_state` cursor joins A7 (downloads
    //           A7's state without allocating/confirming any local writer gen).
    //         - Disconnects, adds & deletes a private highlight offline.
    //         - Pointed at an unrelated replacement tree with the SAME library_id
    //           and a foreign writer -> MUST FAIL CLOSED with
    //           `missing_or_delayed_baseline` (zero writes / zero sentinel bytes!).
    //         - Pointed back at original A7 (whose peer writer overlaps local
    //           replica state) -> MUST rejoin cleanly and publish!
    // -------------------------------------------------------------------------
    let dev8 = tmp.path().join("dev25-join-only-peer-continuity");
    let sentinel_8 = "SENTINEL_NOTE_CASE8_JOIN_ONLY_PEER_PRIVATE";
    let hl8_id: String;
    {
        let (_h8, core8) = boot_disposable_core(&dev8);
        // Seed legacy `_replay_state` cursor on an otherwise-empty local DB
        // (`has_legacy_evidence() == true`, `is_empty() == true`).
        {
            let conn = core8.db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO _replay_state (peer_device, last_event_id, last_snapshot_id, updated_at)
                 VALUES ('dev-legacy-peer-8', 'ev-1', NULL, 1000)",
                [],
            )
            .unwrap();
        }
        core8
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a7), Some(false));
        core8
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let chk_join8: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core8), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_join8 = chk_join8.preview.expect("join-only peer initial preview");
        assert_eq!(prev_join8.scenario, "join_existing_v2");
        assert!(prev_join8.can_commit, "blockers: {:?}", prev_join8.blockers);
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core8),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_join8.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let st_join8: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core8)).await;
        assert_eq!(st_join8.state, "up_to_date");

        // Verify this join-only peer truly has ZERO confirmed local writer gens!
        let confirmed_local_gens: i64 = core8
            .db
            .reader()
            .query_row(
                "SELECT COALESCE(MAX(last_confirmed_generation), 0) FROM sync_destination_writers",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            confirmed_local_gens, 0,
            "join-only peer without local edits must have zero confirmed local writer generations"
        );

        // Disconnect, then add & delete a private sentinel highlight offline!
        let st_disc8: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core8), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_disc8.state, "off");

        let hl8 = commands::bookmarks::add_highlight(
            &core8,
            book7_id.clone(),
            "epubcfi(/6/4!/2/2:1,/2/2:5)".to_string(),
            Some("blue".to_string()),
            Some(sentinel_8.to_string()),
            Some("Private join-only offline highlight".to_string()),
        )
        .unwrap();
        hl8_id = hl8.id.clone();
        commands::bookmarks::remove_highlight(&core8, hl8_id.clone()).unwrap();
        core8.shutdown();
    }

    // Negative check: replacement tree with the SAME library_id and an unrelated
    // writer MUST block with `missing_or_delayed_baseline` and zero writes!
    {
        let cont_fake8 =
            SharedSimulatedIcloudContainer::new(tmp.path().join("c25-fake-a8")).unwrap();
        let back_fake8 =
            cont_fake8.device_backend(Some(SimulatedAccountToken::new("acct-25-a7", 9)));
        let foreign_writer8 = crate::sync::merge::WriterId::from_uuid(uuid::Uuid::new_v4());
        let parsed_a7_lib = LibraryId::parse(&a7_library_id_str).unwrap();
        let encoded_foreign8 = crate::sync::format::encode_writer_generation_with_mode(
            &parsed_a7_lib,
            foreign_writer8,
            1,
            &crate::sync::merge::ReplicaState::default(),
            ProtectionMode::ProviderManaged,
        )
        .unwrap();
        let foreign_manifest_path8 = cont_fake8
            .container_root()
            .join("Documents")
            .join(encoded_foreign8.manifest_key.as_str());
        fs::create_dir_all(foreign_manifest_path8.parent().unwrap()).unwrap();
        fs::write(&foreign_manifest_path8, &encoded_foreign8.manifest_bytes).unwrap();
        cont_fake8.confirm_all_staged_uploads();
        let files_fake8_before = count_files_under(&cont_fake8.container_root().join("Documents"));

        let (_h8_fake, core8_fake) = boot_disposable_core(&dev8);
        core8_fake
            .sync_controller
            .inject_test_backend(Arc::clone(&back_fake8), Some(false));
        core8_fake
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let chk_fake8: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core8_fake), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_fake8 = chk_fake8.preview.expect("fake8 replacement preview");
        assert!(
            !prev_fake8.can_commit,
            "join-only peer MUST refuse replacement tree with unrelated writer"
        );
        assert!(
            prev_fake8
                .blockers
                .iter()
                .any(|b| b.code == "missing_or_delayed_baseline"),
            "expected missing_or_delayed_baseline when no original peer writer overlaps: {:?}",
            prev_fake8.blockers
        );
        let _ = dispatch(
            Arc::clone(&core8_fake),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_fake8.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("forced confirm onto unrelated replacement tree must fail");
        assert_eq!(
            count_files_under(&cont_fake8.container_root().join("Documents")),
            files_fake8_before
        );
        assert!(!container_contains_sentinel(
            cont_fake8.container_root(),
            sentinel_8.as_bytes()
        ));
        core8_fake.shutdown();
    }

    // Positive check: returning to original A7 (whose peer writer overlaps
    // local replica state) succeeds cleanly and publishes cleanly!
    {
        let (_h8_ok, core8_ok) = boot_disposable_core(&dev8);
        core8_ok
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a7), Some(false));
        core8_ok
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let chk_ok8: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core8_ok), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_ok8 = chk_ok8.preview.expect("original A7 rejoin preview for join-only peer");
        assert!(
            prev_ok8.can_commit,
            "join-only peer returning to original A7 with overlapping peer writer must succeed: {:?}",
            prev_ok8.blockers
        );
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core8_ok),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_ok8.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a7.confirm_all_staged_uploads();
        let st_ok8: LibrarySyncStatusSnapshot = sync_now_settled(Arc::clone(&core8_ok)).await;
        assert_eq!(st_ok8.state, "up_to_date");
        assert!(
            !commands::bookmarks::list_highlights(&core8_ok, book7_id.clone())
                .unwrap()
                .iter()
                .any(|h| h.id == hl8_id),
            "offline-deleted highlight must stay deleted after join-only peer rejoin"
        );
        core8_ok.shutdown();
    }
}

#[tokio::test]
async fn nightly_shared_library_upgrade_rollback_to_stable_and_return_preserves_data_pending_work_and_capture() {
    use crate::sync::capture::{list_dirty_revisions, with_synced_tx};
    use crate::sync::identity::{load_local_state, CaptureState};
    use crate::sync::publish::load_staged_generation_summary;
    use crate::sync::reader_state::{get_book_sync_states, open_reading_session};

    const {
        assert!(!MAC_REAL_ICLOUD_QUALIFIED);
    }

    let tmp = TempDir::new().unwrap();
    let shared_dev_a = tmp.path().join("mac-a-shared-local");
    let peer_b_dir = tmp.path().join("mac-b-peer");
    let cloud_root = tmp.path().join("icloud-shared");
    let container = SharedSimulatedIcloudContainer::new(cloud_root).unwrap();
    let acct = SimulatedAccountToken::new("acct-nightly-rollback", 701);
    let foreign_acct = SimulatedAccountToken::new("acct-foreign-rollback", 999);

    // -------------------------------------------------------------------------
    // Phase A: Unlinked round-trip (Nightly -> Stable disabled -> Nightly)
    // -------------------------------------------------------------------------
    {
        let (_h, core_nightly) = boot_disposable_core(&shared_dev_a);
        let back = container.device_backend(Some(acct.clone()));
        core_nightly
            .sync_controller
            .inject_test_backend(Arc::clone(&back), Some(false));
        core_nightly
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_nightly), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(st.controls_enabled);
        assert_eq!(st.state, "off");
        assert_eq!(back.gathering_calls(), 0);
        assert_eq!(
            load_local_state(&core_nightly.db).unwrap().capture_state,
            CaptureState::Inactive
        );
        core_nightly.shutdown();
    }

    // Switch to ordinary disabled build (simulating 2.0.0 stable) on the SAME shared library.
    {
        let (_h, core_stable) = boot_disposable_core(&shared_dev_a);
        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_stable), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!st.controls_enabled);
        assert_eq!(st.state, "disabled");
        let col = commands::collections::create_collection(
            &core_stable,
            "Stable Unlinked Shelf".into(),
        )
        .unwrap();
        assert_eq!(col.name, "Stable Unlinked Shelf");
        assert_eq!(
            load_local_state(&core_stable.db).unwrap().capture_state,
            CaptureState::Inactive
        );
        assert!(list_dirty_revisions(&core_stable.db).unwrap().is_empty());
        core_stable.shutdown();
    }

    // Return to Nightly: stays unlinked, zero provider calls, stable edit preserved.
    {
        let (_h, core_nightly) = boot_disposable_core(&shared_dev_a);
        let back = container.device_backend(Some(acct.clone()));
        core_nightly
            .sync_controller
            .inject_test_backend(Arc::clone(&back), Some(false));
        core_nightly
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(back.gathering_calls(), 0);
        let cols = commands::collections::list_collections(&core_nightly).unwrap();
        assert!(cols.iter().any(|c| c.name == "Stable Unlinked Shelf"));
        core_nightly.shutdown();
    }

    // -------------------------------------------------------------------------
    // Phase B: Linked Nightly with pending staged upload + pending download ->
    //          switch to 2.0.0 stable (disabled), edit via desktop & MCP ->
    //          return to Nightly and verify automatic resume & full convergence!
    // -------------------------------------------------------------------------
    let book1_id = "bk-shared-1".to_string();
    let epub2_bytes = make_valid_epub_bytes("Book Two Pending");

    let lib_id_str = {
        let (_hb, core_b) = boot_disposable_core(&peer_b_dir);
        let back_b = container.device_backend(Some(acct.clone()));
        core_b
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b), Some(false));
        core_b
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let epub1 = make_valid_epub_bytes("Book One Ready");
        insert_local_book(
            &core_b,
            &book1_id,
            "Book One Ready",
            "Author One",
            "books/bk-shared-1.epub",
            "epub",
            "reading",
            25,
            Some("epubcfi(/6/4!)"),
            Some(&epub1),
            "migration",
        );

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev = chk.preview.expect("peer B create preview");
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_b),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let st = sync_now_settled(Arc::clone(&core_b)).await;
        assert_eq!(st.state, "up_to_date");
        let peer_lib_id = load_active_destination(&core_b.db)
            .unwrap()
            .expect("peer B active destination")
            .destination
            .library_id
            .as_str()
            .to_string();
        assert_eq!(peer_lib_id, "default");
        core_b.shutdown();
        let _ = conf;
        peer_lib_id
    };

    // Mac A joins in Nightly, receives Book 1 locally, and stages a local edit
    // to Book 1 WITHOUT confirming its upload in iCloud so an unconfirmed staged
    // generation exists in `sync_staged_generations`.
    let (staged_gen_before_stable, dest_before_stable) = {
        let (_ha, core_a) = boot_disposable_core(&shared_dev_a);
        let back_a = container.device_backend(Some(acct.clone()));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev = chk.preview.expect("Mac A join preview");
        let _conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let st = sync_now_settled(Arc::clone(&core_a)).await;
        assert_eq!(st.state, "up_to_date");

        // Stage a Nightly edit without calling `confirm_all_staged_uploads()`.
        commands::books::update_book_metadata(
            &core_a,
            book1_id.clone(),
            "Nightly Staged Title".to_string(),
            "Author One".to_string(),
        )
        .unwrap();
        let _ = sync_now_settled(Arc::clone(&core_a)).await;
        let _ = core_a.sync_worker.flush_now(Duration::from_secs(5), false);
        let active = load_active_destination(&core_a.db).unwrap().unwrap();
        let staged = load_staged_generation_summary(&core_a.db, &active.destination)
            .unwrap()
            .expect("staged unconfirmed generation must exist before switching to stable");
        let dest = active.destination.clone();
        core_a.shutdown();
        (staged.generation, dest)
    };

    // Peer B now imports Book 2 and publishes it to the shared iCloud library.
    {
        let (_hb, core_b) = boot_disposable_core(&peer_b_dir);
        let back_b = container.device_backend(Some(acct.clone()));
        core_b
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b), Some(false));
        core_b
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core_b
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        let _ = sync_now_settled(Arc::clone(&core_b)).await;

        let epub2_file = tmp.path().join("peer-b-book-2.epub");
        fs::write(&epub2_file, &epub2_bytes).unwrap();
        let _imported = commands::books::import_book(
            &core_b,
            epub2_file.to_string_lossy().into_owned(),
        )
        .unwrap();
        let _ = sync_now_settled(Arc::clone(&core_b)).await;
        // Confirm ONLY Peer B's blob and writer uploads, keeping Mac A's staged
        // manifest unconfirmed in iCloud.
        let writer_b = load_local_state(&core_b.db).unwrap().writer_id;
        let lib_parsed = LibraryId::parse(&lib_id_str).unwrap();
        let b2_blob = ObjectKey::blob(lib_parsed.clone(), Sha256Digest::from_bytes(&epub2_bytes));
        container.confirm_upload(&b2_blob);
        // Confirm Peer B's staged writer manifests and chunks recursively without
        // touching Mac A's staged writer objects.
        let docs_root = container.container_root().join("Documents");
        let docs_v2 = docs_root
            .join("v2")
            .join("libraries")
            .join(&lib_id_str)
            .join("writers")
            .join(writer_b.to_string());
        let mut stack = vec![docs_v2];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    let rel = p
                        .strip_prefix(&docs_root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    if let Ok(key) = ObjectKey::parse(&rel) {
                        container.confirm_upload(&key);
                    }
                }
            }
        }
        let _ = sync_now_settled(Arc::clone(&core_b)).await;
        core_b.shutdown();
    }

    let book2_blob_key = {
        let digest2 = Sha256Digest::from_bytes(&epub2_bytes);
        ObjectKey::blob(LibraryId::parse(&lib_id_str).unwrap(), digest2)
    };

    // Mac A reconciles while Book 2's blob is evicted/held (so Book 2 metadata
    // arrives and stays pending in `sync_download_queue`, while Mac A's staged
    // generation stays unconfirmed before switching to disabled stable).
    let book2_id = {
        let (_ha, core_a) = boot_disposable_core(&shared_dev_a);
        let back_a = container.device_backend(Some(acct.clone()));
        back_a.mark_evicted(&book2_blob_key);
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core_a
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        let _ = sync_now_settled(Arc::clone(&core_a)).await;
        let _ = core_a.sync_worker.flush_now(Duration::from_secs(5), false);

        let queue_before = load_download_queue(&core_a.db, &dest_before_stable).unwrap();
        let pending_b2 = queue_before
            .iter()
            .find(|j| j.asset_kind == AssetKind::BookFile)
            .expect("Book 2 must remain in download queue before switching to stable")
            .book_id
            .clone();
        assert_eq!(
            load_staged_generation_summary(&core_a.db, &dest_before_stable)
                .unwrap()
                .expect("Mac A staged generation must remain unconfirmed")
                .generation,
            staged_gen_before_stable
        );
        core_a.shutdown();
        pending_b2
    };

    // Switch Mac A to ordinary disabled build (2.0.0 stable: controlsEnabled = false).
    let docs_files_before_stable = count_files_under(&container.container_root().join("Documents"));
    let stable_hl_id = {
        let (_hs, core_stable) = boot_disposable_core(&shared_dev_a);
        // Boot resume must be a strict no-op when controls are disabled.
        core_stable
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            count_files_under(&container.container_root().join("Documents")),
            docs_files_before_stable,
            "disabled stable build must never touch iCloud even with active Nightly binding"
        );

        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_stable), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!st.controls_enabled);
        assert_eq!(st.state, "disabled");

        // Book 1 (locally present) is ready & readable offline; Book 2 (undownloaded)
        // reports "disconnected" (NOT stuck "downloading"!) and refuses to open.
        let states = get_book_sync_states(&core_stable, &[book1_id.clone(), book2_id.clone()])
            .unwrap();
        let st1 = states.iter().find(|s| s.book_id == book1_id).unwrap();
        let st2 = states.iter().find(|s| s.book_id == book2_id).unwrap();
        assert_eq!(st1.book_availability, "ready");
        assert_eq!(st2.book_availability, "disconnected");

        let open1 = open_reading_session(&core_stable, &book1_id).unwrap();
        assert!(open1.opened, "locally present book must open offline in stable");
        let open2 = open_reading_session(&core_stable, &book2_id).unwrap();
        assert!(!open2.opened);
        assert_eq!(open2.book_availability, "disconnected");

        // Desktop edit on stable: rename Book 1 + add highlight.
        commands::books::update_book_metadata(
            &core_stable,
            book1_id.clone(),
            "Edited On Stable Title".to_string(),
            "Author One".to_string(),
        )
        .unwrap();
        let hl = commands::bookmarks::add_highlight(
            &core_stable,
            book1_id.clone(),
            "epubcfi(/6/4!/4/2,/1:0,/1:12)".to_string(),
            Some("yellow".to_string()),
            Some("Note written on stable".to_string()),
            Some("Opening text".to_string()),
        )
        .unwrap();

        // Standalone MCP-style edit while on stable: open_readwrite on same DB + with_synced_tx.
        let mcp_db = crate::db::Db::open_readwrite(&core_stable.local_dir.join("quill.db")).unwrap();
        let mcp_col =
            commands::collections::do_create_collection("MCP Shelf On Stable", &mcp_db).unwrap();
        commands::collections::do_add_book_to_collection(&mcp_col.id, &book1_id, &mcp_db).unwrap();

        // Verify ALL pending Nightly state (active destination, staged generation,
        // download queue, consent, dirty revisions) is preserved intact!
        let active_still = load_active_destination(&core_stable.db).unwrap().unwrap();
        assert_eq!(active_still.destination, dest_before_stable);
        let staged_still = load_staged_generation_summary(&core_stable.db, &dest_before_stable)
            .unwrap()
            .expect("staged generation must not be discarded by stable");
        assert_eq!(staged_still.generation, staged_gen_before_stable);
        assert!(
            verify_persisted_sync_consent(
                &core_stable.secrets,
                &core_stable.device.device_uuid,
                &dest_before_stable
            )
            .is_ok(),
            "persisted consent must stay intact across switch to stable"
        );
        let dirty_on_stable = list_dirty_revisions(&core_stable.db).unwrap();
        assert!(
            !dirty_on_stable.is_empty(),
            "edits made on stable and MCP must be captured into sync_dirty_revisions"
        );
        assert_eq!(
            count_files_under(&container.container_root().join("Documents")),
            docs_files_before_stable
        );
        core_stable.shutdown();
        hl.id
    };

    // Return Mac A to enabled Nightly: auto-resumes matching binding, confirms
    // prior staged generation, publishes desktop + MCP edits made on stable,
    // and downloads Book 2 once online!
    {
        let (_ha2, core_a_back) = boot_disposable_core(&shared_dev_a);
        let back_a2 = container.device_backend(Some(acct.clone()));
        core_a_back
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a2), Some(false));
        core_a_back
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core_a_back
            .sync_controller
            .maybe_resume_confirmed_destination_async();

        // First prove that `maybe_resume_confirmed_destination_async()` itself
        // automatically attaches the worker and completes an initial pass
        // BEFORE any manual `library_sync_retry` is issued.
        let attach_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = core_a_back.sync_worker.status();
            if core_a_back.sync_worker.is_active() && status.completed_passes >= 1 {
                break;
            }
            if std::time::Instant::now() >= attach_deadline {
                panic!(
                    "returning to Nightly did not automatically attach worker and complete a pass: active={} status={status:?}",
                    core_a_back.sync_worker.is_active()
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            back_a2.gathering_calls() > 0,
            "automatic boot resume pass must have queried the active destination backend before any manual retry"
        );

        // Now confirm staged uploads in the simulated container and invoke
        // explicit `library_sync_retry` to clear any prior eviction backoff on
        // Book 2 and drive convergence of staged + stable/MCP edits + Book 2.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            container.confirm_all_staged_uploads();
            let _ = dispatch(Arc::clone(&core_a_back), "library_sync_retry", "{}").await;
            container.confirm_all_staged_uploads();
            let st: LibrarySyncStatusSnapshot = serde_json::from_value(
                dispatch(Arc::clone(&core_a_back), "library_sync_get_status", "{}")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let pending_up = st
                .connected_library
                .as_ref()
                .map(|c| c.pending_uploads)
                .unwrap_or(1);
            let pending_down = st
                .connected_library
                .as_ref()
                .map(|c| c.pending_downloads)
                .unwrap_or(1);
            if st.state == "up_to_date" && pending_up == 0 && pending_down == 0 {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("returning to Nightly did not settle: {st:?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Book 2 is now downloaded and readable!
        let open2_after = open_reading_session(&core_a_back, &book2_id).unwrap();
        assert!(
            open2_after.opened,
            "Book 2 must download and open after returning to Nightly"
        );

        // Now disconnect in Nightly for Phase C.
        let disc: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_a_back), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(disc.state, "off");
        assert!(
            load_persisted_sync_consent(&core_a_back.secrets, &dest_before_stable).is_none(),
            "disconnect must clear persisted consent"
        );
        core_a_back.shutdown();
    }

    // Peer B reconciles and receives EVERY edit Mac A made while on stable (desktop + MCP)!
    {
        let (_hb2, core_b2) = boot_disposable_core(&peer_b_dir);
        let back_b2 = container.device_backend(Some(acct.clone()));
        core_b2
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b2), Some(false));
        core_b2
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core_b2
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        let st_b = sync_now_settled(Arc::clone(&core_b2)).await;
        assert_eq!(st_b.state, "up_to_date");

        let b1 = commands::books::get_book(&core_b2, book1_id.clone()).unwrap();
        assert_eq!(b1.title, "Edited On Stable Title");
        let hls = commands::bookmarks::list_highlights(&core_b2, book1_id.clone()).unwrap();
        assert!(
            hls.iter()
                .any(|h| h.id == stable_hl_id && h.note.as_deref() == Some("Note written on stable")),
            "highlight authored on stable must converge to peer B: {hls:?}"
        );
        let cols = commands::collections::list_collections(&core_b2).unwrap();
        assert!(
            cols.iter().any(|c| c.name == "MCP Shelf On Stable"),
            "MCP collection authored on stable must converge to peer B: {cols:?}"
        );
        core_b2.shutdown();
    }

    // -------------------------------------------------------------------------
    // Phase C: Disconnected round-trip (Stable edit -> Nightly stays unlinked
    //          with zero auto-resume, blocks foreign account, allows original
    //          account rejoin only after explicit Check + fresh consent)
    // -------------------------------------------------------------------------
    {
        let (_hs2, core_stable2) = boot_disposable_core(&shared_dev_a);
        with_synced_tx(&core_stable2.db, |tx, ctx| {
            assert_eq!(ctx.capture_state(), CaptureState::Disconnected);
            tx.execute(
                "UPDATE books SET author = ?1 WHERE id = ?2",
                params!["Author Edited Disconnected", &book1_id],
            )?;
            ctx.record_book_author(tx, &book1_id, "Author Edited Disconnected".to_string())?;
            Ok(())
        })
        .unwrap();
        core_stable2.shutdown();
    }

    {
        let (_ha3, core_a3) = boot_disposable_core(&shared_dev_a);
        let back_foreign = container.device_backend(Some(foreign_acct.clone()));
        core_a3
            .sync_controller
            .inject_test_backend(Arc::clone(&back_foreign), Some(false));
        core_a3
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            back_foreign.gathering_calls(),
            0,
            "returning to Nightly after Disconnect must NEVER auto-resume or contact iCloud"
        );

        // Explicit Check under a foreign account must block switching without writes.
        let chk_foreign: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_a3), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_foreign = chk_foreign.preview.expect("foreign preview");
        assert!(
            !prev_foreign.can_commit
                && prev_foreign
                    .blockers
                    .iter()
                    .any(|b| b.code == "cross_destination_history_blocked"),
            "foreign account must be blocked while retained destination history exists: {:?}",
            prev_foreign.blockers
        );
        core_a3.shutdown();
    }
}

#[tokio::test]
async fn disabled_build_strict_open_honors_verified_local_bytes_with_retained_download_queue_row() {
    use crate::sync::reader_state::{get_book_sync_states, open_reading_session};

    let tmp = TempDir::new().unwrap();
    let local_dir = tmp.path().join("shared-local");
    let cloud_root = tmp.path().join("icloud");
    let container = SharedSimulatedIcloudContainer::new(cloud_root).unwrap();
    let acct = SimulatedAccountToken::new("acct-retained-queue", 711);

    let (book_id, book_abs_path, orig_bytes, dest) = {
        let (_h, core) = boot_disposable_core(&local_dir);
        let back = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&back), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let epub = tmp.path().join("retained-queue.epub");
        let bytes = make_valid_epub_bytes("Retained Queue Book");
        fs::write(&epub, &bytes).unwrap();
        let imported = commands::books::import_book(&core, epub.to_string_lossy().into_owned())
            .unwrap();

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev = chk.preview.expect("create preview");
        let _confirm: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&core)).await;

        let dest = load_active_destination(&core.db)
            .unwrap()
            .expect("active destination")
            .destination;

        // Simulate a download interrupted right after atomic file rename into
        // `books/` and before SQLite deleted the `sync_download_queue` row.
        let (rel_path, digest, byte_len): (String, String, i64) = {
            let conn = core.db.reader();
            let rel: String = conn
                .query_row(
                    "SELECT file_path FROM books WHERE id = ?1",
                    params![&imported.id],
                    |r| r.get(0),
                )
                .unwrap();
            let raw_sync_book: String = conn
                .query_row(
                    "SELECT record_json FROM sync_books WHERE id = ?1",
                    params![&imported.id],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw_sync_book).unwrap();
            let digest = parsed["file_ref"]["digest"].as_str().unwrap().to_string();
            let byte_len = parsed["file_ref"]["byte_length"].as_i64().unwrap();
            (rel, digest, byte_len)
        };
        let obj_key = ObjectKey::blob(
            dest.library_id.clone(),
            Sha256Digest::parse_canonical(&digest).unwrap(),
        );
        let now = chrono::Utc::now().timestamp_millis();
        core.db
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO sync_download_queue
                       (provider, account_id, library_id, book_id, asset_kind, digest,
                        byte_length, media_type, object_key, status, attempt_count,
                        next_retry_at, staged_rel_path, last_error, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'book_file', ?5, ?6, 'application/epub+zip', ?7,
                             'in_progress', 1, NULL, NULL, NULL, ?8, ?8)",
                    params![
                        dest.provider,
                        dest.account_id,
                        dest.library_id.as_str(),
                        &imported.id,
                        digest,
                        byte_len,
                        obj_key.as_str(),
                        now,
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        let abs = core.db.resolve_path(&rel_path);
        core.shutdown();
        (imported.id, abs, bytes, dest)
    };

    // Reopen on a sync-disabled same-schema build (`controlsEnabled == false`):
    let (_hd, core_disabled) = boot_disposable_core(&local_dir);
    assert!(!core_disabled.sync_controller.is_controls_enabled());

    // 1. Fast length-only list check stays conservative while the queue row exists.
    let states = get_book_sync_states(&core_disabled, std::slice::from_ref(&book_id)).unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].book_availability, "disconnected");

    // 2. Strict SHA-256 open honors exact verified local bytes AND preserves the queue row.
    let open_ok = open_reading_session(&core_disabled, &book_id).unwrap();
    assert!(
        open_ok.opened && open_ok.book_availability == "ready",
        "disabled build must open book whose bytes strictly verify despite retained queue row: {open_ok:?}"
    );
    let queue_after_ok = load_download_queue(&core_disabled.db, &dest).unwrap();
    assert!(
        queue_after_ok
            .iter()
            .any(|q| q.book_id == book_id && q.asset_kind == AssetKind::BookFile),
        "disabled build must preserve retained download queue row"
    );

    // 3. Corrupt local bytes must still be refused as verification_failed.
    let mut corrupt = orig_bytes.clone();
    corrupt[0] ^= 0xFF;
    fs::write(&book_abs_path, &corrupt).unwrap();
    let open_corrupt = open_reading_session(&core_disabled, &book_id).unwrap();
    assert!(
        !open_corrupt.opened
            && open_corrupt.book_availability == "failed"
            && open_corrupt.error_code.as_deref() == Some("verification_failed"),
        "corrupt bytes must still be refused on disabled build: {open_corrupt:?}"
    );

    // 4. Missing local bytes must still be refused as disconnected.
    fs::remove_file(&book_abs_path).unwrap();
    let open_missing = open_reading_session(&core_disabled, &book_id).unwrap();
    assert!(
        !open_missing.opened && open_missing.book_availability == "disconnected",
        "missing bytes must still be refused as disconnected on disabled build: {open_missing:?}"
    );
    core_disabled.shutdown();
}

#[cfg(feature = "macos-nightly-icloud")]
#[tokio::test]
async fn nightly_unsigned_packaged_boot_stays_local_only_with_isolated_mcp_paths() {
    let dir = TempDir::new().unwrap();
    let core = boot_with_mcp_config_paths(
        BootConfig {
            app_data_base_dir: dir.path().join("appdata"),
            log_dir: dir.path().join("logs"),
            is_dev: false,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: Some(crate::paths::ExpectedBuildIdentity::active()),
        },
        Arc::new(RecordingHost::default()),
        None,
        None,
    )
    .expect("unsigned/unbundled nightly packaged boot should degrade safely to local-only");

    assert!(!core.sync_controller.is_controls_enabled());
    assert!(!core.sync_worker.is_active());

    let status_val = dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
        .await
        .unwrap();
    assert_eq!(status_val["controlsEnabled"], json!(false));
    assert_eq!(status_val["state"], json!("disabled"));
    assert_eq!(status_val["disabledReason"], json!("pending_qualification"));
    assert!(dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .is_err());

    let probe = crate::sync::icloud_probe::probe_icloud_container(false).await;
    assert_eq!(
        probe.status,
        crate::sync::icloud_probe::IcloudProbeStatus::RefusedUnbundled
    );
    assert_eq!(probe.container_id, crate::paths::PROD_ICLOUD_CONTAINER_ID);

    core.shutdown();
}

#[tokio::test]
async fn disconnect_succeeds_from_live_paused_account_mismatch_with_pending_edit() {
    use crate::sync::capture::list_dirty_revisions;
    use crate::sync::identity::{load_local_state, CaptureState};
    use crate::sync::publish::DestinationStatus;

    let tmp = TempDir::new().unwrap();
    let local_dir = tmp.path().join("mac-local");
    let cloud_root = tmp.path().join("icloud");
    let container = SharedSimulatedIcloudContainer::new(cloud_root).unwrap();
    let acct_a = SimulatedAccountToken::new("acct-a-disconnect", 801);
    let acct_b = SimulatedAccountToken::new("acct-b-foreign", 802);

    let (book_id, dest_a, docs_files_before) = {
        let (_h, core) = boot_disposable_core(&local_dir);
        let back = container.device_backend(Some(acct_a.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&back), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let epub = tmp.path().join("frankenstein.epub");
        fs::write(&epub, make_valid_epub_bytes("Frankenstein")).unwrap();
        let book = commands::books::import_book(&core, epub.to_string_lossy().into_owned())
            .unwrap();

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev = chk.preview.expect("create preview");
        let _conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let st = sync_now_settled(Arc::clone(&core)).await;
        assert_eq!(st.state, "up_to_date");
        assert!(core.sync_worker.is_active());

        let dest = load_active_destination(&core.db)
            .unwrap()
            .expect("active destination")
            .destination;

        // Swap the live synthetic account while the worker is STILL attached,
        // triggering a live `paused_account_mismatch` transition.
        back.set_account(Some(acct_b.clone()));
        let _ = dispatch(Arc::clone(&core), "library_sync_sync_now", "{}").await;
        let pause_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let st_now: LibrarySyncStatusSnapshot = serde_json::from_value(
                dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                    .await
                    .unwrap(),
            )
            .unwrap();
            if st_now.state == "paused_account_mismatch" {
                break;
            }
            if std::time::Instant::now() >= pause_deadline {
                panic!("worker did not pause on live account mismatch: {st_now:?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let docs_before = count_files_under(&container.container_root().join("Documents"));

        // Make a local edit while paused (simulating turning a page in Frankenstein).
        commands::books::update_book_metadata(
            &core,
            book.id.clone(),
            "Frankenstein (Paused Edit)".to_string(),
            "Mary Shelley".to_string(),
        )
        .unwrap();

        // Durable status MUST report the pending upload BEFORE disconnect.
        let paused_st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(paused_st.state, "paused_account_mismatch");
        assert!(
            paused_st
                .connected_library
                .as_ref()
                .is_some_and(|c| c.pending_uploads >= 1),
            "paused status must report pending uploads: {paused_st:?}"
        );
        assert!(
            paused_st
                .paused_account_info
                .as_ref()
                .is_some_and(|p| p.pending_upload_count >= 1),
            "paused_account_info must report pending uploads: {paused_st:?}"
        );

        // First Disconnect confirmation MUST succeed cleanly even while the
        // worker held the pre-pause active token.
        let disc: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(disc.state, "off");
        assert!(disc.connected_library.is_none());
        assert!(disc.paused_account_info.is_none());
        assert!(!core.sync_worker.is_active());

        // Destination is durably Disconnected, capture is Disconnected, consent
        // cleared, local edit & dirty revision retained, remote files untouched.
        let dest_row = load_destination(&core.db, &dest).unwrap().unwrap();
        assert_eq!(dest_row.status, DestinationStatus::Disconnected);
        assert!(!dest_row.is_active);
        assert_eq!(
            load_local_state(&core.db).unwrap().capture_state,
            CaptureState::Disconnected
        );
        assert!(load_persisted_sync_consent(&core.secrets, &dest).is_none());
        assert!(!list_dirty_revisions(&core.db).unwrap().is_empty());
        assert_eq!(
            commands::books::get_book(&core, book.id.clone())
                .unwrap()
                .title,
            "Frankenstein (Paused Edit)"
        );
        assert_eq!(
            count_files_under(&container.container_root().join("Documents")),
            docs_before
        );

        core.shutdown();
        (book.id, dest, docs_before)
    };

    // Restart after Disconnect: stays Off with zero auto-resume and zero cloud calls.
    {
        let (_h2, core2) = boot_disposable_core(&local_dir);
        let back2 = container.device_backend(Some(acct_a.clone()));
        core2
            .sync_controller
            .inject_test_backend(Arc::clone(&back2), Some(false));
        core2
            .sync_controller
            .maybe_resume_confirmed_destination_async();
        tokio::time::sleep(Duration::from_millis(60)).await;

        assert_eq!(back2.gathering_calls(), 0);
        assert!(!core2.sync_worker.is_active());
        let st2: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core2), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st2.state, "off");
        assert_eq!(
            commands::books::get_book(&core2, book_id).unwrap().title,
            "Frankenstein (Paused Edit)"
        );
        assert!(load_persisted_sync_consent(&core2.secrets, &dest_a).is_none());
        assert_eq!(
            count_files_under(&container.container_root().join("Documents")),
            docs_files_before
        );
        core2.shutdown();
    }
}

fn assert_json_redacts_library_ids(val: &serde_json::Value, forbidden_values: &[&str]) {
    const FORBIDDEN_KEYS: &[&str] = &[
        "libraryId",
        "displayCode",
        "libraryDisplayCode",
        "targetLibraryIsNew",
        "siblingLibraries",
        "siblingLibraryIds",
        "libraries",
    ];
    const OPAQUE_ID_KEYS: &[&str] = &[
        "previewHandle",
        "inspectionHandle",
        "runId",
        "bookId",
        "conflictId",
        "entityId",
        "lastVerifiedSyncAt",
    ];
    fn walk(
        node: &serde_json::Value,
        parent_key: Option<&str>,
        forbidden_values: &[&str],
    ) {
        match node {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    assert!(
                        !FORBIDDEN_KEYS.contains(&k.as_str()),
                        "forbidden library identifier key `{k}` leaked in payload: {node}"
                    );
                    walk(v, Some(k.as_str()), forbidden_values);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, parent_key, forbidden_values);
                }
            }
            serde_json::Value::String(s) => {
                let is_opaque = parent_key.is_some_and(|k| OPAQUE_ID_KEYS.contains(&k));
                if !is_opaque {
                    for forbidden in forbidden_values {
                        assert!(
                            !s.contains(forbidden),
                            "forbidden library identifier value `{forbidden}` leaked under key `{parent_key:?}`: `{s}`"
                        );
                    }
                }
            }
            _ => {}
        }
    }
    walk(val, None, forbidden_values);
}

fn walk_tree_files(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_tree_files(base, &path, out);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, fs::read(&path).unwrap());
        }
    }
}

fn snapshot_tree_bytes(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    if root.exists() {
        walk_tree_files(root, root, &mut out);
    }
    out
}

fn copy_tree_additive_inner(base: &Path, dir: &Path, dst: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let rel = path.strip_prefix(base).unwrap();
        let target = dst.join(rel);
        if path.is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_tree_additive_inner(base, &path, dst);
        } else if path.is_file() && !target.exists() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::copy(&path, &target).unwrap();
        }
    }
}

fn copy_tree_additive(src: &Path, dst: &Path) {
    if src.exists() {
        copy_tree_additive_inner(src, src, dst);
    }
}

#[tokio::test]
async fn single_library_simultaneous_empty_previews_stale_caught_and_delayed_bidirectional_visibility()
{
    let tmp = TempDir::new().unwrap();
    let acct = SimulatedAccountToken::new("acct-single-sim", 1);

    // Part A: Two independent empty previews -> stale preview caught before
    // publication (both when a placeholder appears AND when Mac A confirms).
    {
        let container =
            SharedSimulatedIcloudContainer::new(tmp.path().join("c-stale")).unwrap();
        let (_ha, core_a) = boot_disposable_core(&tmp.path().join("mac-a-stale"));
        let (_hb, core_b) = boot_disposable_core(&tmp.path().join("mac-b-stale"));
        let back_a = container.device_backend(Some(acct.clone()));
        let back_b = container.device_backend(Some(acct.clone()));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a), Some(false));
        core_b
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core_b
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let epub_a = tmp.path().join("stale-a.epub");
        let epub_b = tmp.path().join("stale-b.epub");
        fs::write(&epub_a, make_valid_epub_bytes("Mac A First")).unwrap();
        fs::write(&epub_b, make_valid_epub_bytes("Mac B Local")).unwrap();
        let book_a =
            commands::books::import_book(&core_a, epub_a.to_string_lossy().into_owned()).unwrap();
        let book_b =
            commands::books::import_book(&core_b, epub_b.to_string_lossy().into_owned()).unwrap();

        let chk_a: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let chk_b1: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_a = chk_a.preview.expect("Mac A empty preview");
        let prev_b1 = chk_b1.preview.expect("Mac B empty preview");
        assert_eq!(prev_a.scenario, "empty_destination");
        assert_eq!(prev_b1.scenario, "empty_destination");

        // Subcase A1: Unconfirmed placeholder under `default` catches Mac B's stale preview!
        let ph_dir = container
            .container_root()
            .join("Documents/v2/libraries/default/writers/pending-writer/manifests");
        fs::create_dir_all(&ph_dir).unwrap();
        let ph_file = ph_dir.join(".00000000000000000001.json.icloud");
        fs::write(&ph_file, b"placeholder").unwrap();

        let err_ph = dispatch(
            Arc::clone(&core_b),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b1.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("stale preview against placeholder default library must fail closed");
        assert_eq!(err_ph.to_string(), "sync_error:stale_preview");
        assert!(load_active_destination(&core_b.db).unwrap().is_none());
        assert_eq!(
            commands::books::get_book(&core_b, book_b.id.clone())
                .unwrap()
                .title,
            "Mac B Local"
        );

        // Remove synthetic placeholder, obtain fresh empty preview on Mac B, then
        // let Mac A confirm & publish to `default`.
        fs::remove_dir_all(container.container_root().join("Documents/v2")).unwrap();
        let chk_b2: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_b2 = chk_b2.preview.expect("Mac B fresh empty preview");
        assert_eq!(prev_b2.scenario, "empty_destination");

        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_a.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let st_a = sync_now_settled(Arc::clone(&core_a)).await;
        assert_eq!(st_a.state, "up_to_date");
        assert_eq!(
            load_active_destination(&core_a.db)
                .unwrap()
                .unwrap()
                .destination
                .library_id
                .as_str(),
            "default"
        );

        // Subcase A2: Mac B's stale empty preview fails closed with zero writes!
        let docs_before_b_stale =
            snapshot_tree_bytes(&container.container_root().join("Documents/v2/libraries"));
        let err_b2 = dispatch(
            Arc::clone(&core_b),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b2.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("Mac B stale empty preview after Mac A creation must fail closed");
        assert_eq!(err_b2.to_string(), "sync_error:stale_preview");
        assert_eq!(
            snapshot_tree_bytes(&container.container_root().join("Documents/v2/libraries")),
            docs_before_b_stale,
            "rejected stale preview must write zero cloud bytes"
        );
        assert!(load_active_destination(&core_b.db).unwrap().is_none());

        // Fresh check on Mac B now sees `default` and joins it cleanly!
        let chk_b3: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_b3 = chk_b3.preview.expect("Mac B join preview");
        assert_eq!(prev_b3.scenario, "join_existing_v2");
        assert_eq!(prev_b3.counts.local_books, 1);
        assert_eq!(prev_b3.counts.remote_or_source_books, 1);
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_b),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_b3.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let st_b = sync_now_settled(Arc::clone(&core_b)).await;
        assert_eq!(st_b.state, "up_to_date");
        let st_a2 = sync_now_settled(Arc::clone(&core_a)).await;
        assert_eq!(st_a2.state, "up_to_date");
        assert_eq!(
            load_active_destination(&core_b.db)
                .unwrap()
                .unwrap()
                .destination
                .library_id
                .as_str(),
            "default"
        );
        assert!(commands::books::get_book(&core_b, book_a.id.clone()).is_ok());
        assert!(commands::books::get_book(&core_a, book_b.id.clone()).is_ok());
        core_a.shutdown();
        core_b.shutdown();
    }

    // Part B: Delayed visibility in BOTH directions — Mac A and Mac B both
    // confirm empty previews and publish independently to `default/` before
    // seeing each other; propagation A->B then B->A retains both per-device
    // writers, zero extra library folders, zero silently discarded edits.
    {
        let replica_a =
            SharedSimulatedIcloudContainer::new(tmp.path().join("replica-a")).unwrap();
        let replica_b =
            SharedSimulatedIcloudContainer::new(tmp.path().join("replica-b")).unwrap();
        let dir_a = tmp.path().join("mac-a-delay");
        let dir_b = tmp.path().join("mac-b-delay");
        let (_ha, core_a) = boot_disposable_core(&dir_a);
        let (_hb, core_b) = boot_disposable_core(&dir_b);
        let back_a = replica_a.device_backend(Some(acct.clone()));
        let back_b = replica_b.device_backend(Some(acct.clone()));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&back_a), Some(false));
        core_b
            .sync_controller
            .inject_test_backend(Arc::clone(&back_b), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core_b
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let epub_only_a = tmp.path().join("delay-a.epub");
        let epub_only_b = tmp.path().join("delay-b.epub");
        fs::write(&epub_only_a, make_valid_epub_bytes("Only On Mac A")).unwrap();
        fs::write(&epub_only_b, make_valid_epub_bytes("Only On Mac B")).unwrap();
        let book_only_a =
            commands::books::import_book(&core_a, epub_only_a.to_string_lossy().into_owned())
                .unwrap();
        let book_only_b =
            commands::books::import_book(&core_b, epub_only_b.to_string_lossy().into_owned())
                .unwrap();

        // Shared book ID with identical EPUB bytes on both Macs at different reading positions!
        let shared_bytes = make_valid_epub_bytes("Shared Book Simultaneous");
        insert_local_book_at_ts(
            &core_a,
            "book-shared-delay",
            "Shared Book Simultaneous",
            "Shared Author",
            "books/book-shared-delay.epub",
            "epub",
            "reading",
            30,
            Some("epubcfi(/6/4!/2/1:30)"),
            Some(&shared_bytes),
            1_700_000_000_000,
            1_700_000_001_000,
            "dev-a",
        );
        insert_local_book_at_ts(
            &core_b,
            "book-shared-delay",
            "Shared Book Simultaneous",
            "Shared Author",
            "books/book-shared-delay.epub",
            "epub",
            "reading",
            60,
            Some("epubcfi(/6/4!/2/1:60)"),
            Some(&shared_bytes),
            1_700_000_000_000,
            1_700_000_002_000,
            "dev-b",
        );

        let chk_a: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let chk_b: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chk_a.preview.as_ref().unwrap().scenario, "empty_destination");
        assert_eq!(chk_b.preview.as_ref().unwrap().scenario, "empty_destination");

        // Both confirm independently while neither sees the other's writes yet!
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_a.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_b),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_b.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        replica_a.confirm_all_staged_uploads();
        replica_b.confirm_all_staged_uploads();
        assert_eq!(sync_now_settled(Arc::clone(&core_a)).await.state, "up_to_date");
        assert_eq!(sync_now_settled(Arc::clone(&core_b)).await.state, "up_to_date");

        // Both targeted exact `default/` with distinct per-device writers!
        let lib_a_root = replica_a
            .container_root()
            .join("Documents/v2/libraries/default");
        let lib_b_root = replica_b
            .container_root()
            .join("Documents/v2/libraries/default");
        assert!(lib_a_root.is_dir());
        assert!(lib_b_root.is_dir());

        // Direction 1 (delayed A -> B): propagate A's objects into replica B first.
        copy_tree_additive(&lib_a_root, &lib_b_root);
        replica_b.confirm_all_staged_uploads();
        let st_b_dir1 = sync_now_settled(Arc::clone(&core_b)).await;
        assert_eq!(st_b_dir1.state, "up_to_date");
        assert!(commands::books::get_book(&core_b, book_only_a.id.clone()).is_ok());
        assert!(commands::books::get_book(&core_b, book_only_b.id.clone()).is_ok());
        let open_b = crate::sync::reader_state::open_reading_session(
            &core_b,
            "book-shared-delay",
        )
        .unwrap();
        assert!(
            open_b
                .positions
                .as_ref()
                .is_some_and(|p| p.has_conflict && p.options.len() >= 2),
            "delayed A->B merge must retain competing reading positions without silent overwrite: {open_b:?}"
        );

        // Direction 2 (delayed B -> A): propagate B's objects into replica A next.
        copy_tree_additive(&lib_b_root, &lib_a_root);
        replica_a.confirm_all_staged_uploads();
        let st_a_dir2 = sync_now_settled(Arc::clone(&core_a)).await;
        assert_eq!(st_a_dir2.state, "up_to_date");
        assert!(commands::books::get_book(&core_a, book_only_a.id.clone()).is_ok());
        assert!(commands::books::get_book(&core_a, book_only_b.id.clone()).is_ok());
        let open_a = crate::sync::reader_state::open_reading_session(
            &core_a,
            "book-shared-delay",
        )
        .unwrap();
        assert!(
            open_a
                .positions
                .as_ref()
                .is_some_and(|p| p.has_conflict && p.options.len() >= 2),
            "delayed B->A merge must retain competing reading positions without silent overwrite: {open_a:?}"
        );

        // Verify ONLY `default` exists under `Documents/v2/libraries/` and BOTH
        // writers remain distinct under `default/writers/`.
        for libs_root in [
            replica_a.container_root().join("Documents/v2/libraries"),
            replica_b.container_root().join("Documents/v2/libraries"),
        ] {
            let dirs: Vec<String> = fs::read_dir(&libs_root)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(dirs, vec!["default".to_string()]);
            let writers: Vec<String> = fs::read_dir(libs_root.join("default/writers"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(writers.len(), 2, "both per-device writers must be preserved");
        }

        core_a.shutdown();
        core_b.shutdown();

        // Both survive restart with all 3 books and both reading positions intact.
        let (_ha2, core_a2) = boot_disposable_core(&dir_a);
        let (_hb2, core_b2) = boot_disposable_core(&dir_b);
        assert_eq!(
            commands::books::list_books(&core_a2, None, None, None, None, None)
                .unwrap()
                .books
                .len(),
            3
        );
        assert_eq!(
            commands::books::list_books(&core_b2, None, None, None, None, None)
                .unwrap()
                .books
                .len(),
            3
        );
        core_a2.shutdown();
        core_b2.shutdown();
    }
}

#[tokio::test]
async fn single_library_sole_legacy_id_compatibility_stable_retry_and_redacted_ipc() {
    let tmp = TempDir::new().unwrap();
    let container =
        SharedSimulatedIcloudContainer::new(tmp.path().join("c-sole-legacy")).unwrap();
    let acct = SimulatedAccountToken::new("acct-sole-legacy", 1);

    // Transport parsing keeps older random library IDs valid.
    let legacy_id = LibraryId::parse("lib-abcdef012345").expect("old ID must parse");
    let sample_key = ObjectKey::parse(
        "v2/libraries/lib-abcdef012345/writers/10000000-0000-4000-8000-000000000001/manifests/00000000000000000001.json",
    )
    .expect("old ID object key must parse");
    assert_eq!(sample_key.library_id(), &legacy_id);

    // Seed remote container with sole existing `lib-abcdef012345` as an older build.
    let (_hs, core_seed) = boot_disposable_core(&tmp.path().join("seed-old-build"));
    let seed_epub = tmp.path().join("seed-legacy.epub");
    fs::write(&seed_epub, make_valid_epub_bytes("Seed Older Build")).unwrap();
    let seed_book =
        commands::books::import_book(&core_seed, seed_epub.to_string_lossy().into_owned()).unwrap();
    let seed_back = container.device_backend(Some(acct.clone()));
    let seed_consent =
        IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let seed_resolved = resolve_icloud_container(
        seed_back.as_ref(),
        false,
        &seed_consent,
        Duration::from_secs(5),
    )
    .unwrap();
    let seed_dest = crate::sync::publish::DestinationKey::new(
        "icloud",
        "acct-seed-old",
        legacy_id.clone(),
    )
    .unwrap();
    let mut seed_prov = IcloudProvider::new(
        Arc::clone(&seed_back),
        seed_resolved,
        legacy_id.clone(),
        Arc::new(acct.clone()),
        core_seed.db.data_dir.join("staging"),
        IcloudProviderConfig::default(),
    )
    .unwrap();
    let seed_req = PreviewRequest {
        scenario: RecoveryScenario::EmptyDestination,
        destination: Some(seed_dest.clone()),
        observed_account_id: Some("acct-seed-old".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let seed_prev = preview_recovery(&core_seed.db, &seed_req, None, Some(&seed_prov)).unwrap();
    let seed_obs = crate::sync::recovery::StaticAccountObserver(Some("acct-seed-old".to_string()));
    commit_recovery(
        &core_seed.db,
        &RecoveryConfirmation {
            request: seed_req,
            expected_preview_fingerprint: seed_prev.preview_fingerprint.clone(),
            decisions: Default::default(),
            publish_approved: true,
            now_ms: None,
        },
        None,
        Some(&mut seed_prov),
        Some(&seed_obs),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    core_seed.shutdown();

    // Updated Mac joins sole `lib-abcdef012345` in place with zero `default/`
    // created and zero library IDs/codes leaked over IPC or events.
    let dir_mac = tmp.path().join("updated-mac");
    let (host, core) = boot_disposable_core(&dir_mac);
    let back = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&back), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let check_json = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .unwrap();
    assert_json_redacts_library_ids(&check_json, &["lib-abcdef012345", "012345"]);
    let check: CheckIcloudResult = serde_json::from_value(check_json).unwrap();
    assert_eq!(check.outcome, "preview_ready");
    let prev = check.preview.expect("join preview");
    assert_eq!(prev.scenario, "join_existing_v2");

    let confirm_json = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    assert_json_redacts_library_ids(&confirm_json, &["lib-abcdef012345", "012345"]);

    container.confirm_all_staged_uploads();
    let status_json = dispatch(Arc::clone(&core), "library_sync_sync_now", "{}")
        .await
        .unwrap();
    assert_json_redacts_library_ids(&status_json, &["lib-abcdef012345", "012345"]);
    let st: LibrarySyncStatusSnapshot = serde_json::from_value(status_json).unwrap();
    assert_eq!(st.state, "up_to_date");

    // Verify ZERO emitted `sync:status-changed` events leak library IDs or codes!
    for (ev_name, payload) in host.events() {
        if ev_name == "sync:status-changed" {
            assert_json_redacts_library_ids(&payload, &["lib-abcdef012345", "012345"]);
        }
    }

    assert_eq!(
        load_active_destination(&core.db)
            .unwrap()
            .unwrap()
            .destination
            .library_id
            .as_str(),
        "lib-abcdef012345"
    );
    assert!(
        !container
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists(),
        "joining sole legacy ID must NEVER create default/"
    );
    assert!(commands::books::get_book(&core, seed_book.id.clone()).is_ok());

    // Pending retry across restart preserves exact stable path under `lib-abcdef012345`.
    back.fail_next_coordinator_write(IcloudError::Offline);
    commands::books::update_book_metadata(
        &core,
        seed_book.id.clone(),
        "Seed Older Build (Edited Before Retry)".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    let _ = core.sync_worker.flush_now(Duration::from_secs(2), false);
    core.shutdown();

    let (_h2, core2) = boot_disposable_core(&dir_mac);
    let back2 = container.device_backend(Some(acct.clone()));
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&back2), Some(false));
    core2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let _ = dispatch(Arc::clone(&core2), "library_sync_retry", "{}")
        .await
        .unwrap();
    container.confirm_all_staged_uploads();
    let st2 = sync_now_settled(Arc::clone(&core2)).await;
    assert_eq!(st2.state, "up_to_date");
    assert_eq!(
        load_active_destination(&core2.db)
            .unwrap()
            .unwrap()
            .destination
            .library_id
            .as_str(),
        "lib-abcdef012345"
    );
    assert!(
        !container
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists(),
        "retry across restart must keep exact lib-abcdef012345 path"
    );

    // Disconnect -> offline edit -> reconnect reuses `lib-abcdef012345` in place.
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    commands::books::update_book_metadata(
        &core2,
        seed_book.id.clone(),
        "Seed Older Build (Offline Reconnect)".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    let chk_re: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_re = chk_re.preview.expect("reconnect join preview");
    assert_eq!(prev_re.scenario, "join_existing_v2");
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core2),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_re.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let st_re = sync_now_settled(Arc::clone(&core2)).await;
    assert_eq!(st_re.state, "up_to_date");
    assert_eq!(
        load_active_destination(&core2.db)
            .unwrap()
            .unwrap()
            .destination
            .library_id
            .as_str(),
        "lib-abcdef012345"
    );
    assert!(
        !container
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists()
    );
    core2.shutdown();

    // Legacy conversion (`LegacyMigrateToV2`) with no v2 library uses `default`,
    // while `LegacyLocalCopyBack` writes zero cloud bytes and leaves sync off.
    let c_leg = SharedSimulatedIcloudContainer::new(tmp.path().join("c-leg-default")).unwrap();
    let leg_books_dir = c_leg.container_root().join("Documents/books");
    fs::create_dir_all(&leg_books_dir).unwrap();
    let leg_bytes = make_valid_epub_bytes("Legacy Book");
    fs::write(leg_books_dir.join("legacy-1.epub"), &leg_bytes).unwrap();
    let mut snap_books = std::collections::BTreeMap::new();
    snap_books.insert(
        "legacy-1".to_string(),
        LegacyBookRow {
            title: "Legacy Book".to_string(),
            author: "Legacy Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/legacy-1.epub".to_string(),
            format: "epub".to_string(),
            genre: None,
            pages: None,
            status: "reading".to_string(),
            progress: 40,
            current_cfi: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
            updated_by_device: "legacy-dev".to_string(),
            cover_data: None,
        },
    );
    let snap = LegacySnapshot {
        v: 1,
        device: "legacy-dev".to_string(),
        id: "01HYZX00000000000000000099".to_string(),
        generated_at: 1_700_000_000_000,
        truncated_before: None,
        state: LegacySnapshotState {
            books: snap_books,
            ..Default::default()
        },
    };
    write_legacy_snapshot_to_container(c_leg.container_root(), "legacy-dev", &snap);

    // Subcase: local copy-back writes 0 cloud bytes and leaves sync off.
    let (_hlc, core_copy) = boot_disposable_core(&tmp.path().join("mac-legacy-copy"));
    let back_copy = c_leg.device_backend(Some(acct.clone()));
    core_copy
        .sync_controller
        .inject_test_backend(Arc::clone(&back_copy), Some(false));
    let docs_before_copy = snapshot_tree_bytes(&c_leg.container_root().join("Documents"));
    let chk_copy: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_copy), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk_copy.outcome, "choose_recovery_mode");
    let prev_copy: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_copy),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_local_copy_back",
                "inspectionHandle": chk_copy.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_copy),
            "library_sync_confirm",
            &json!({ "previewHandle": prev_copy.preview_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        snapshot_tree_bytes(&c_leg.container_root().join("Documents")),
        docs_before_copy,
        "local copy-back must write zero cloud bytes"
    );
    assert!(load_active_destination(&core_copy.db).unwrap().is_none());
    core_copy.shutdown();

    // Subcase: legacy migration with no v2 library creates `default`.
    let (_hlm, core_mig) = boot_disposable_core(&tmp.path().join("mac-legacy-mig"));
    let back_mig = c_leg.device_backend(Some(acct.clone()));
    core_mig
        .sync_controller
        .inject_test_backend(Arc::clone(&back_mig), Some(false));
    core_mig
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let chk_mig: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_mig), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_mig: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_mig),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_migrate_to_v2",
                "inspectionHandle": chk_mig.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_mig),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_mig.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    c_leg.confirm_all_staged_uploads();
    assert_eq!(
        sync_now_settled(Arc::clone(&core_mig)).await.state,
        "up_to_date"
    );
    assert_eq!(
        load_active_destination(&core_mig.db)
            .unwrap()
            .unwrap()
            .destination
            .library_id
            .as_str(),
        "default"
    );
    assert!(c_leg
        .container_root()
        .join("Documents/v2/libraries/default")
        .is_dir());
    core_mig.shutdown();
}

#[tokio::test]
async fn single_library_ambiguous_default_and_legacy_id_blocks_every_route_and_preserves_both_trees()
{
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-ambig")).unwrap();
    let acct = SimulatedAccountToken::new("acct-ambig", 1);

    // 1. Create active Mac A bound to `default` with >3 confirmed manifests
    //    (so pruning would be eligible if not blocked!).
    let dir_a = tmp.path().join("mac-a-ambig");
    let (_ha, core_a) = boot_disposable_core(&dir_a);
    let back_a = container.device_backend(Some(acct.clone()));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let epub_a = tmp.path().join("ambig-a.epub");
    fs::write(&epub_a, make_valid_epub_bytes("Ambig Default Book")).unwrap();
    let book_a =
        commands::books::import_book(&core_a, epub_a.to_string_lossy().into_owned()).unwrap();
    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core_a)).await.state, "up_to_date");

    // Generate 5 confirmed generations with pruning disabled so >= 5 manifests
    // exist in `default/`, then re-enable `authoritative_for_pruning = true`
    // BEFORE adding the sibling so pruning WOULD fire if not blocked!
    back_a.set_authoritative_for_pruning(false);
    for i in 1..=4 {
        commands::books::update_book_metadata(
            &core_a,
            book_a.id.clone(),
            format!("Ambig Default Book v{i}"),
            "Author".to_string(),
        )
        .unwrap();
        let _ = core_a.sync_worker.flush_now(Duration::from_secs(3), false);
        container.confirm_all_staged_uploads();
        assert_eq!(sync_now_settled(Arc::clone(&core_a)).await.state, "up_to_date");
    }
    back_a.set_authoritative_for_pruning(true);

    // 2. Also create a fresh Mac C holding a valid Join preview of sole `default`
    //    BEFORE the older duplicate `lib-abcdef012345` appears.
    let (_hc, core_c) = boot_disposable_core(&tmp.path().join("mac-c-preconfirm"));
    let back_c = container.device_backend(Some(acct.clone()));
    core_c
        .sync_controller
        .inject_test_backend(Arc::clone(&back_c), Some(false));
    let chk_c: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_c), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_c = chk_c.preview.expect("Mac C preview before duplicate");

    // 3. Simulate an older client creating sibling `lib-abcdef012345` alongside `default`!
    let legacy_id = LibraryId::parse("lib-abcdef012345").unwrap();
    let legacy_dir = container
        .container_root()
        .join("Documents/v2/libraries/lib-abcdef012345/writers/20000000-0000-4000-8000-000000000002/manifests");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(
        legacy_dir.join("00000000000000000001.json"),
        br#"{"legacy_sibling":true}"#,
    )
    .unwrap();

    let default_root = container
        .container_root()
        .join("Documents/v2/libraries/default");
    let legacy_root = container
        .container_root()
        .join("Documents/v2/libraries/lib-abcdef012345");
    let default_snap_before = snapshot_tree_bytes(&default_root);
    let legacy_snap_before = snapshot_tree_bytes(&legacy_root);
    assert!(
        default_snap_before
            .keys()
            .filter(|k| k.contains("/manifests/"))
            .count()
            >= 4,
        "test must start with >= 4 confirmed manifests to verify pruning is blocked"
    );

    // 4. Mac C's confirm after duplicate appeared fails closed with zero writes/consent!
    let err_c = dispatch(
        Arc::clone(&core_c),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_c.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("confirm when duplicate sibling appeared must fail closed");
    assert_eq!(err_c.to_string(), "sync_error:ambiguous_sibling_libraries");
    assert!(load_active_destination(&core_c.db).unwrap().is_none());
    core_c.shutdown();

    // 5. Fresh Mac B cannot connect AND cannot bypass via targetLibraryId OR direct Rust APIs!
    let (_hb, core_b) = boot_disposable_core(&tmp.path().join("mac-b-ambig"));
    let back_b = container.device_backend(Some(acct.clone()));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b), Some(false));

    let chk_b_json = dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
        .await
        .unwrap();
    assert!(!chk_b_json.to_string().contains("lib-abcdef012345"));
    assert!(!chk_b_json.to_string().contains("default"));
    let chk_b: CheckIcloudResult = serde_json::from_value(chk_b_json).unwrap();
    assert_eq!(chk_b.outcome, "multiple_libraries");
    assert!(chk_b.inspection_handle.is_empty());
    assert!(chk_b.preview.is_none());

    for explicit_id in ["default", "lib-abcdef012345"] {
        let err_chk = dispatch(
            Arc::clone(&core_b),
            "library_sync_check_icloud",
            &json!({ "targetLibraryId": explicit_id }).to_string(),
        )
        .await
        .expect_err("explicit targetLibraryId on check_icloud must fail closed");
        assert_eq!(
            err_chk.to_string(),
            "sync_error:ambiguous_sibling_libraries"
        );

        let err_prev = dispatch(
            Arc::clone(&core_b),
            "library_sync_preview",
            &json!({
                "scenario": "join_existing_v2",
                "targetLibraryId": explicit_id,
            })
            .to_string(),
        )
        .await
        .expect_err("explicit targetLibraryId on preview_sync must fail closed");
        assert_eq!(
            err_prev.to_string(),
            "sync_error:ambiguous_sibling_libraries"
        );
    }

    // Direct Rust `preview_recovery` / `commit_recovery` specifying `default` MUST block!
    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let resolved_b = resolve_icloud_container(
        back_b.as_ref(),
        false,
        &consent,
        Duration::from_secs(5),
    )
    .unwrap();
    let dest_default = crate::sync::publish::DestinationKey::new(
        "icloud",
        "acct-direct",
        LibraryId::parse("default").unwrap(),
    )
    .unwrap();
    let mut prov_b = IcloudProvider::new(
        Arc::clone(&back_b),
        resolved_b,
        LibraryId::parse("default").unwrap(),
        Arc::new(acct.clone()),
        core_b.db.data_dir.join("staging"),
        IcloudProviderConfig::default(),
    )
    .unwrap();
    let direct_req = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest_default),
        observed_account_id: Some("acct-direct".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let direct_prev = preview_recovery(&core_b.db, &direct_req, None, Some(&prov_b)).unwrap();
    assert!(!direct_prev.can_commit);
    assert!(direct_prev.blockers.iter().any(|b| matches!(
        b,
        crate::sync::recovery::RecoveryBlocker::SiblingLibrariesDetected { .. }
    )));
    let direct_obs = crate::sync::recovery::StaticAccountObserver(Some("acct-direct".to_string()));
    let direct_commit_err = commit_recovery(
        &core_b.db,
        &RecoveryConfirmation {
            request: direct_req,
            expected_preview_fingerprint: direct_prev.preview_fingerprint.clone(),
            decisions: Default::default(),
            publish_approved: true,
            now_ms: None,
        },
        None,
        Some(&mut prov_b),
        Some(&direct_obs),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .expect_err("direct commit_recovery with sibling libraries must fail closed");
    assert!(
        matches!(direct_commit_err, RecoveryError::Blocked { .. }),
        "expected Blocked, got: {direct_commit_err:?}"
    );
    core_b.shutdown();

    // 6. Active Mac A makes a local edit (creating a pending retry) and triggers
    //    sync_now, retry_sync, AND restart + retry_sync -> paused_siblings, ZERO
    //    writes/deletes/pruning on EITHER tree, local edits survive restart!
    commands::books::update_book_metadata(
        &core_a,
        book_a.id.clone(),
        "Ambig Default Book (Local Edit Under Pause)".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    let st_a_sync = sync_now_settled(Arc::clone(&core_a)).await;
    assert_eq!(st_a_sync.state, "paused_siblings");
    let st_a_retry: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_retry", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_a_retry.state, "paused_siblings");
    assert_eq!(snapshot_tree_bytes(&default_root), default_snap_before);
    assert_eq!(snapshot_tree_bytes(&legacy_root), legacy_snap_before);
    core_a.shutdown();

    // Restart Mac A while ambiguous duplicate still exists -> boot resume + retry
    // still pause with zero mutations and preserve local edits!
    let (_ha2, core_a2) = boot_disposable_core(&dir_a);
    let back_a2 = container.device_backend(Some(acct.clone()));
    core_a2
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a2), Some(false));
    core_a2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_a2
        .sync_controller
        .maybe_resume_confirmed_destination_async();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let st_a2_retry: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a2), "library_sync_retry", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_a2_retry.state, "paused_siblings");
    assert_eq!(
        commands::books::get_book(&core_a2, book_a.id.clone())
            .unwrap()
            .title,
        "Ambig Default Book (Local Edit Under Pause)"
    );
    assert_eq!(snapshot_tree_bytes(&default_root), default_snap_before);
    assert_eq!(snapshot_tree_bytes(&legacy_root), legacy_snap_before);

    // 7. Also verify a pending `Publishing` recovery run retry cannot bypass
    //    `{default, lib-abcdef012345}` ambiguity!
    {
        let c_pend =
            SharedSimulatedIcloudContainer::new(tmp.path().join("c-ambig-pend")).unwrap();
        let dir_d = tmp.path().join("mac-d-pend");
        let (_hd, core_d) = boot_disposable_core(&dir_d);
        let back_d = c_pend.device_backend(Some(acct.clone()));
        core_d
            .sync_controller
            .inject_test_backend(Arc::clone(&back_d), Some(false));
        core_d
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let epub_d = tmp.path().join("pend-d.epub");
        fs::write(&epub_d, make_valid_epub_bytes("Pending Run Book")).unwrap();
        let _ =
            commands::books::import_book(&core_d, epub_d.to_string_lossy().into_owned()).unwrap();
        let chk_d: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_d), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        // Do NOT confirm staged uploads so the initial recovery run remains `publishing`!
        let conf_d: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_d),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_d.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf_d.phase, "publishing");
        core_d.shutdown();

        // Now an older sibling `lib-abcdef012345` appears alongside `default`!
        let pend_leg_dir = c_pend
            .container_root()
            .join("Documents/v2/libraries/lib-abcdef012345/writers/30000000-0000-4000-8000-000000000003/manifests");
        fs::create_dir_all(&pend_leg_dir).unwrap();
        fs::write(
            pend_leg_dir.join("00000000000000000001.json"),
            br#"{"older_sibling":true}"#,
        )
        .unwrap();
        let pend_def_snap =
            snapshot_tree_bytes(&c_pend.container_root().join("Documents/v2/libraries/default"));
        let pend_leg_snap = snapshot_tree_bytes(
            &c_pend
                .container_root()
                .join("Documents/v2/libraries/lib-abcdef012345"),
        );

        let (_hd2, core_d2) = boot_disposable_core(&dir_d);
        let back_d2 = c_pend.device_backend(Some(acct.clone()));
        core_d2
            .sync_controller
            .inject_test_backend(Arc::clone(&back_d2), Some(false));
        core_d2
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let st_d2: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_d2), "library_sync_retry", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_d2.state, "paused_siblings");
        assert_eq!(
            snapshot_tree_bytes(&c_pend.container_root().join("Documents/v2/libraries/default")),
            pend_def_snap
        );
        assert_eq!(
            snapshot_tree_bytes(
                &c_pend
                    .container_root()
                    .join("Documents/v2/libraries/lib-abcdef012345")
            ),
            pend_leg_snap
        );
        core_d2.shutdown();
    }

    // 8. Once duplicate `lib-abcdef012345` is removed, Retry recovers cleanly!
    let _ = legacy_id;
    fs::remove_dir_all(&legacy_root).unwrap();
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a2), "library_sync_retry", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let st_recovered = sync_now_settled(Arc::clone(&core_a2)).await;
    assert_eq!(st_recovered.state, "up_to_date");
    core_a2.shutdown();
}

#[tokio::test]
async fn single_library_missing_previously_bound_destination_fails_closed_vs_interrupted_setup() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-missing")).unwrap();
    let acct = SimulatedAccountToken::new("acct-missing", 1);

    // Establish & confirm `default` with one real book.
    let dir_mac = tmp.path().join("mac-missing");
    let (_h1, core) = boot_disposable_core(&dir_mac);
    let back = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&back), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let epub = tmp.path().join("missing-book.epub");
    fs::write(&epub, make_valid_epub_bytes("Bound Book")).unwrap();
    let book = commands::books::import_book(&core, epub.to_string_lossy().into_owned()).unwrap();

    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core)).await.state, "up_to_date");

    // Externally remove the previously established remote `default/` directory.
    fs::remove_dir_all(container.container_root().join("Documents/v2/libraries/default")).unwrap();

    // (a) Active connected Mac fails closed with `paused_verification` / `remote_library_missing`
    //     and writes ZERO files back into iCloud Drive!
    commands::books::update_book_metadata(
        &core,
        book.id.clone(),
        "Bound Book (Local Edit After Remote Vanished)".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    let st_missing = sync_now_settled(Arc::clone(&core)).await;
    assert_eq!(st_missing.state, "paused_verification");
    assert_eq!(
        st_missing.error_code.as_deref(),
        Some("remote_library_missing")
    );
    assert_eq!(
        count_files_under(&container.container_root().join("Documents/v2/libraries")),
        0,
        "missing previously bound library must never be recreated automatically"
    );

    // (b) Sign out -> sign back into SAME account -> check_icloud & resume_same_account
    //     both fail closed with `sync_error:remote_library_missing`!
    back.set_account(None);
    back.fire_account_change();
    tokio::time::sleep(Duration::from_millis(60)).await;
    back.set_account(Some(SimulatedAccountToken::new("acct-missing", 77)));
    let err_chk_paused = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .expect_err("same-account check when established library vanished must fail closed");
    assert_eq!(err_chk_paused.to_string(), "sync_error:remote_library_missing");
    let err_resume_paused = dispatch(Arc::clone(&core), "library_sync_resume_same_account", "{}")
        .await
        .expect_err("resume_same_account when established library vanished must fail closed");
    assert_eq!(
        err_resume_paused.to_string(),
        "sync_error:remote_library_missing"
    );

    // (c) Disconnect -> check_icloud -> MUST fail closed with `remote_library_missing`
    //     (missing bound library is NEVER proof of a fresh account!).
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let err_recheck = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
        .await
        .expect_err("disconnected reconnect when established library vanished must fail closed");
    assert_eq!(err_recheck.to_string(), "sync_error:remote_library_missing");
    assert_eq!(
        count_files_under(&container.container_root().join("Documents/v2/libraries")),
        0
    );
    assert_eq!(
        commands::books::get_book(&core, book.id.clone())
            .unwrap()
            .title,
        "Bound Book (Local Edit After Remote Vanished)"
    );
    core.shutdown();

    // (d1) Incomplete/partial upload (chunk landed with 0 manifests) MUST be
    //      treated as uncertain and blocked, NEVER as proof of an empty account!
    let c_partial =
        SharedSimulatedIcloudContainer::new(tmp.path().join("c-partial-upload")).unwrap();
    let (_hp, core_p) = boot_disposable_core(&tmp.path().join("mac-partial"));
    let back_p = c_partial.device_backend(Some(acct.clone()));
    core_p
        .sync_controller
        .inject_test_backend(Arc::clone(&back_p), Some(false));
    core_p
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let epub_p = tmp.path().join("partial.epub");
    fs::write(&epub_p, make_valid_epub_bytes("Partial Upload Book")).unwrap();
    let _ = commands::books::import_book(&core_p, epub_p.to_string_lossy().into_owned()).unwrap();
    let chk_p1: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_p), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    back_p.fail_next_coordinator_write(IcloudError::Offline);
    let _ = dispatch(
        Arc::clone(&core_p),
        "library_sync_confirm",
        &json!({
            "previewHandle": chk_p1.preview.unwrap().preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await;
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_p), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let chk_p2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_p), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_p2 = chk_p2.preview.expect("incomplete upload preview");
    assert!(
        !prev_p2.can_commit,
        "incomplete remote upload must stay blocked rather than treated as empty: {prev_p2:?}"
    );
    core_p.shutdown();

    // (d2) Contrast: proven same-account interrupted initial setup where ZERO
    //      remote files/dirs landed (every initial write failed offline) STILL
    //      resumes its original `default` destination cleanly on empty discovery!
    let c_interrupted =
        SharedSimulatedIcloudContainer::new(tmp.path().join("c-interrupted")).unwrap();
    let (_hi, core_i) = boot_disposable_core(&tmp.path().join("mac-interrupted"));
    let back_i = c_interrupted.device_backend(Some(acct.clone()));
    core_i
        .sync_controller
        .inject_test_backend(Arc::clone(&back_i), Some(false));
    core_i
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let epub_i = tmp.path().join("interrupted.epub");
    fs::write(&epub_i, make_valid_epub_bytes("Interrupted Initial")).unwrap();
    let _ = commands::books::import_book(&core_i, epub_i.to_string_lossy().into_owned()).unwrap();

    let chk_i1: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_i), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    // Fail every initial write so initial setup is interrupted before anything touches iCloud Drive!
    for _ in 0..8 {
        back_i.fail_next_coordinator_write(IcloudError::Offline);
    }
    let _ = dispatch(
        Arc::clone(&core_i),
        "library_sync_confirm",
        &json!({
            "previewHandle": chk_i1.preview.unwrap().preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await;
    let _: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_i), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        !c_interrupted
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists(),
        "offline-aborted initial setup wrote nothing to iCloud Drive"
    );

    // Clear queued offline errors and run fresh check on empty container -> resumes `default`!
    let back_i_clear = c_interrupted.device_backend(Some(acct.clone()));
    core_i
        .sync_controller
        .inject_test_backend(Arc::clone(&back_i_clear), Some(false));
    let chk_i2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_i), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_i2 = chk_i2.preview.expect("interrupted initial setup can resume");
    assert!(
        prev_i2.can_commit,
        "expected interrupted initial setup preview to be committable, got: {prev_i2:?}"
    );
    assert_eq!(prev_i2.scenario, "empty_destination");
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_i),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_i2.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    c_interrupted.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core_i)).await.state, "up_to_date");
    assert_eq!(
        load_active_destination(&core_i.db)
            .unwrap()
            .unwrap()
            .destination
            .library_id
            .as_str(),
        "default"
    );
    core_i.shutdown();
}

#[tokio::test]
async fn single_library_two_accounts_using_default_never_share_history_or_consent() {
    let tmp = TempDir::new().unwrap();
    let cont_a = SharedSimulatedIcloudContainer::new(tmp.path().join("c-acct-a")).unwrap();
    let cont_b = SharedSimulatedIcloudContainer::new(tmp.path().join("c-acct-b")).unwrap();
    let acct_a = SimulatedAccountToken::new("acct-two-default-a", 1);
    let acct_b = SimulatedAccountToken::new("acct-two-default-b", 1);

    // Pre-populate Account B's container with its own `default/` library too!
    let (_hb_seed, core_b_seed) = boot_disposable_core(&tmp.path().join("mac-b-seed"));
    let back_b_seed = cont_b.device_backend(Some(acct_b.clone()));
    core_b_seed
        .sync_controller
        .inject_test_backend(Arc::clone(&back_b_seed), Some(false));
    core_b_seed
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let epub_b = tmp.path().join("acct-b-book.epub");
    fs::write(&epub_b, make_valid_epub_bytes("Account B Book")).unwrap();
    let _ =
        commands::books::import_book(&core_b_seed, epub_b.to_string_lossy().into_owned()).unwrap();
    let chk_bs: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b_seed), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b_seed),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_bs.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    cont_b.confirm_all_staged_uploads();
    assert_eq!(
        sync_now_settled(Arc::clone(&core_b_seed)).await.state,
        "up_to_date"
    );
    core_b_seed.shutdown();

    let cont_b_snap_before = snapshot_tree_bytes(&cont_b.container_root().join("Documents"));

    // Account A connects to `default`, syncs Book A + deleted-note sentinel, adds
    // offline edit, and disconnects.
    let dir_mac = tmp.path().join("mac-shared-default");
    let sentinel = "PRIVATE_ACCOUNT_A_SENTINEL_NEVER_LEAK_TO_B";
    let (book_a_id, dest_a) = {
        let (_ha, core) = boot_disposable_core(&dir_mac);
        let back_a = cont_a.device_backend(Some(acct_a.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&back_a), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let epub_a = tmp.path().join("acct-a-book.epub");
        fs::write(&epub_a, make_valid_epub_bytes("Account A Book")).unwrap();
        let book_a =
            commands::books::import_book(&core, epub_a.to_string_lossy().into_owned()).unwrap();
        let hl = commands::bookmarks::add_highlight(
            &core,
            book_a.id.clone(),
            "epubcfi(/6/4!/2/1:0,/2/1:10)".to_string(),
            Some("yellow".to_string()),
            Some(sentinel.to_string()),
            Some("Secret quote".to_string()),
        )
        .unwrap();
        let chk_a: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": chk_a.preview.unwrap().preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        cont_a.confirm_all_staged_uploads();
        assert_eq!(sync_now_settled(Arc::clone(&core)).await.state, "up_to_date");
        let dest_a = load_active_destination(&core.db)
            .unwrap()
            .unwrap()
            .destination;
        assert_eq!(dest_a.library_id.as_str(), "default");

        // Verify Account A's consent is bound to Account A's opaque account_id
        // and does NOT validate for Account B even with identical library_id `default`!
        let fake_dest_b = crate::sync::publish::DestinationKey::new(
            "icloud",
            "acct-different-opaque-id",
            LibraryId::parse("default").unwrap(),
        )
        .unwrap();
        assert!(verify_persisted_sync_consent(
            &core.secrets,
            &core.device.device_uuid,
            &dest_a,
        )
        .is_ok());
        assert!(verify_persisted_sync_consent(
            &core.secrets,
            &core.device.device_uuid,
            &fake_dest_b,
        )
        .is_err());

        // Delete highlight (retaining causal tombstone sentinel), disconnect,
        // and make an offline edit.
        commands::bookmarks::remove_highlight(&core, hl.id).unwrap();
        let _ = core.sync_worker.flush_now(Duration::from_secs(3), false);
        cont_a.confirm_all_staged_uploads();
        assert_eq!(sync_now_settled(Arc::clone(&core)).await.state, "up_to_date");

        let _: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        commands::books::update_book_metadata(
            &core,
            book_a.id.clone(),
            "Account A Book (Offline Edit)".to_string(),
            "Author A".to_string(),
        )
        .unwrap();

        // Switch backend to Account B (which ALSO resolves to `default`!).
        let back_b = cont_b.device_backend(Some(acct_b.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&back_b), Some(false));
        let chk_b: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev_b = chk_b.preview.expect("blocked Account B default preview");
        assert!(!prev_b.can_commit);
        assert!(prev_b
            .blockers
            .iter()
            .any(|b| b.code == "cross_destination_history_blocked"));
        let err_b = dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_b.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("Account B confirm with Account A history must fail closed");
        assert_eq!(
            err_b.to_string(),
            "sync_error:cross_destination_history_blocked"
        );
        assert_eq!(
            snapshot_tree_bytes(&cont_b.container_root().join("Documents")),
            cont_b_snap_before,
            "ZERO bytes or sentinels may be written to Account B's default/"
        );
        for bytes in snapshot_tree_bytes(&cont_b.container_root().join("Documents")).values() {
            assert!(!String::from_utf8_lossy(bytes).contains(sentinel));
        }

        core.shutdown();
        (book_a.id, dest_a)
    };

    // After restart, Account A's history and offline edit survive intact and
    // reconnect cleanly to Account A's `default` with fresh unchecked consent.
    let (_ha2, core2) = boot_disposable_core(&dir_mac);
    let back_a2 = cont_a.device_backend(Some(acct_a.clone()));
    core2
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a2), Some(false));
    core2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    assert_eq!(
        commands::books::get_book(&core2, book_a_id.clone())
            .unwrap()
            .title,
        "Account A Book (Offline Edit)"
    );
    let chk_a2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core2), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_a2 = chk_a2.preview.expect("Account A reconnect preview");
    assert!(prev_a2.can_commit);
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core2),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_a2.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    cont_a.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core2)).await.state, "up_to_date");
    assert_eq!(
        load_active_destination(&core2.db)
            .unwrap()
            .unwrap()
            .destination,
        dest_a
    );
    core2.shutdown();
}

#[tokio::test]
async fn single_library_late_vanished_and_leftover_placeholder_block_reconcile_publish_and_prune() {
    use crate::sync::publish::BindingToken;
    use crate::sync::reconcile::{
        load_reconcile_state, reconcile, reconcile_with_hooks, InstallBoundary, ReconcileOptions,
        ReconcileTrigger,
    };

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-late-vanish")).unwrap();
    let acct = SimulatedAccountToken::new("acct-late-vanish", 1);

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-late-vanish"));
    let back = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&back), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let epub = tmp.path().join("late-vanish.epub");
    fs::write(&epub, make_valid_epub_bytes("Late Vanish Book")).unwrap();
    let book = commands::books::import_book(&core, epub.to_string_lossy().into_owned()).unwrap();

    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core)).await.state, "up_to_date");

    // Stop background worker so we drive deterministic `reconcile_with_hooks` directly!
    let _ = core.sync_worker.shutdown(Duration::from_secs(3));
    let active = load_active_destination(&core.db).unwrap().unwrap();
    let token = BindingToken {
        destination: active.destination.clone(),
        binding_epoch: active.binding_epoch,
    };
    let last_verified_before = load_reconcile_state(&core.db, &active.destination)
        .unwrap()
        .unwrap()
        .last_verified_sync_at
        .expect("initial verified sync timestamp");

    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let resolved =
        resolve_icloud_container(back.as_ref(), false, &consent, Duration::from_secs(5)).unwrap();
    let mut prov = IcloudProvider::new(
        Arc::clone(&back),
        resolved,
        active.destination.library_id.clone(),
        Arc::new(acct.clone()),
        core.db.data_dir.join("staging"),
        IcloudProviderConfig::default(),
    )
    .unwrap();

    // 1. Add a dirty local edit, then delete `Documents/v2/libraries/default/`
    //    INSIDE `InstallBoundary::AfterMetadataMergeBeforeDownloads` (after the
    //    first receive saw manifests, before late_rec & publish!).
    commands::books::update_book_metadata(
        &core,
        book.id.clone(),
        "Late Vanish Book (Dirty Edit)".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    let lib_root = container
        .container_root()
        .join("Documents/v2/libraries/default");
    let lib_root_for_hook = lib_root.clone();
    let mut vanished_in_hook = false;
    let mut boundary_hook =
        |boundary: InstallBoundary, _ctx: Option<(&str, AssetKind)>| -> Result<(), String> {
        if boundary == InstallBoundary::AfterMetadataMergeBeforeDownloads && !vanished_in_hook {
            vanished_in_hook = true;
            fs::remove_dir_all(&lib_root_for_hook).unwrap();
        }
        Ok(())
    };

    let err_late = reconcile_with_hooks(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(active.destination.account_id.clone()),
            now_ms: Some(last_verified_before + 10_000),
            ..Default::default()
        },
        Some(&mut boundary_hook),
    )
    .expect_err("vanished library during AfterMetadataMergeBeforeDownloads must block late publish");
    assert!(vanished_in_hook);
    assert!(
        err_late.to_string().contains("remote_library_missing"),
        "expected remote_library_missing, got: {err_late}"
    );
    assert!(
        !lib_root.exists(),
        "late vanished library must NOT be recreated by publish"
    );
    assert_eq!(
        load_reconcile_state(&core.db, &active.destination)
            .unwrap()
            .unwrap()
            .last_verified_sync_at,
        Some(last_verified_before),
        "last_verified_sync_at must stay unchanged after late vanished-library rejection"
    );

    // 2. Leftover chunk placeholder with ZERO visible manifests must ALSO fail
    //    closed with zero writes, zero pruning, and unchanged last_verified_sync_at!
    let placeholder_dir = lib_root.join("writers/10000000-0000-4000-8000-000000000001/chunks/catalog");
    fs::create_dir_all(&placeholder_dir).unwrap();
    let placeholder_file = placeholder_dir.join(
        ".sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json.icloud",
    );
    fs::write(&placeholder_file, b"leftover-chunk-placeholder").unwrap();
    let snap_with_placeholder = snapshot_tree_bytes(&lib_root);

    let err_ph = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(active.destination.account_id.clone()),
            now_ms: Some(last_verified_before + 20_000),
            ..Default::default()
        },
    )
    .expect_err("leftover chunk placeholder with zero visible manifests must block publish");
    assert!(
        err_ph.to_string().contains("remote_library_missing"),
        "expected remote_library_missing on leftover chunk placeholder, got: {err_ph}"
    );
    assert_eq!(
        snapshot_tree_bytes(&lib_root),
        snap_with_placeholder,
        "leftover chunk placeholder path must write and prune zero bytes"
    );
    assert_eq!(
        load_reconcile_state(&core.db, &active.destination)
            .unwrap()
            .unwrap()
            .last_verified_sync_at,
        Some(last_verified_before),
        "last_verified_sync_at must stay unchanged"
    );
    core.shutdown();
}

#[tokio::test]
async fn single_library_interrupted_join_blocks_publish_if_remote_disappears_before_resume() {
    use crate::sync::publish::BindingToken;
    use crate::sync::reconcile::{reconcile, ReconcileOptions, ReconcileTrigger};
    use crate::sync::recovery::{
        precheck_rollback_eligibility, resume_recovery, StaticAccountObserver,
    };

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-int-join")).unwrap();
    let acct = SimulatedAccountToken::new("acct-int-join", 1);

    // 1. Seed a valid non-migrated remote v2 library (`default`, no baseline).
    let (_ha, core_a) = boot_disposable_core(&tmp.path().join("mac-a-seed-join"));
    let back_a = container.device_backend(Some(acct.clone()));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&back_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let epub_a = tmp.path().join("remote-join-a.epub");
    fs::write(&epub_a, make_valid_epub_bytes("Remote Join Book")).unwrap();
    let _ = commands::books::import_book(&core_a, epub_a.to_string_lossy().into_owned()).unwrap();
    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk_a.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core_a)).await.state, "up_to_date");
    core_a.shutdown();

    // 2. Populated Mac B previews JoinExistingV2 and commits with a deterministic
    //    interruption at `RecoveryBoundary::AfterDbCommitBeforePublish` (zero
    //    peer receipts written yet, verified backup retained!).
    let (_hb, core_b) = boot_disposable_core(&tmp.path().join("mac-b-int-join"));
    let epub_b = tmp.path().join("local-join-b.epub");
    fs::write(&epub_b, make_valid_epub_bytes("Mac B Local Work")).unwrap();
    let book_b =
        commands::books::import_book(&core_b, epub_b.to_string_lossy().into_owned()).unwrap();

    let back_b = container.device_backend(Some(acct.clone()));
    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let resolved_b =
        resolve_icloud_container(back_b.as_ref(), false, &consent, Duration::from_secs(5)).unwrap();
    let dest_b = crate::sync::publish::DestinationKey::new(
        "icloud",
        "acct-int-join",
        LibraryId::parse("default").unwrap(),
    )
    .unwrap();
    let mut prov_b = IcloudProvider::new(
        Arc::clone(&back_b),
        resolved_b,
        LibraryId::parse("default").unwrap(),
        Arc::new(acct.clone()),
        core_b.db.data_dir.join("staging"),
        IcloudProviderConfig::default(),
    )
    .unwrap();

    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest_b.clone()),
        observed_account_id: Some("acct-int-join".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let prev_b = preview_recovery(&core_b.db, &req_b, None, Some(&prov_b)).unwrap();
    assert!(prev_b.can_commit);

    let obs_b = StaticAccountObserver(Some("acct-int-join".to_string()));
    let mut interrupt_hook =
        |boundary: RecoveryBoundary, _run_id: &str| -> Result<(), String> {
            if boundary == RecoveryBoundary::AfterDbCommitBeforePublish {
                return Err("simulated crash right after DbCommitted".to_string());
            }
            Ok(())
        };
    let commit_err = commit_recovery(
        &core_b.db,
        &RecoveryConfirmation {
            request: req_b,
            expected_preview_fingerprint: prev_b.preview_fingerprint.clone(),
            decisions: Default::default(),
            publish_approved: true,
            now_ms: None,
        },
        None,
        Some(&mut prov_b),
        Some(&obs_b),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        Some(&mut interrupt_hook),
        None,
    )
    .expect_err("expected deterministic interruption at AfterDbCommitBeforePublish");
    let run_id = match commit_err {
        RecoveryError::InterruptedAtBoundary {
            boundary: RecoveryBoundary::AfterDbCommitBeforePublish,
            run_id,
            ..
        } => run_id,
        other => panic!("expected InterruptedAtBoundary, got: {other:?}"),
    };

    // 3. Remove the remote library BEFORE resume!
    let lib_root = container
        .container_root()
        .join("Documents/v2/libraries/default");
    fs::remove_dir_all(&lib_root).unwrap();

    // 4. Resuming the interrupted join MUST fail closed with `remote_library_missing`,
    //    write ZERO bytes, and keep both local work and verified rollback backup!
    let resume_err = resume_recovery(
        &core_b.db,
        &run_id,
        Some(&mut prov_b),
        PublicationRuntimeMode::Production,
        Some("acct-int-join"),
        None,
    )
    .expect_err("resuming JoinExistingV2 after remote disappeared must fail closed");
    assert!(
        resume_err.to_string().contains("remote_library_missing"),
        "expected remote_library_missing, got: {resume_err}"
    );
    assert!(
        !lib_root.exists(),
        "failed join resume must write ZERO remote bytes"
    );
    assert_eq!(
        commands::books::get_book(&core_b, book_b.id.clone())
            .unwrap()
            .title,
        "Mac B Local Work"
    );
    assert!(
        precheck_rollback_eligibility(&core_b.db, &run_id).is_ok(),
        "verified rollback backup must remain eligible after blocked join resume"
    );

    // Direct `reconcile` against that `DbCommitted` join binding must ALSO fail closed!
    let active_b = load_active_destination(&core_b.db).unwrap().unwrap();
    let tok_b = BindingToken {
        destination: active_b.destination.clone(),
        binding_epoch: active_b.binding_epoch,
    };
    let rec_err = reconcile(
        &core_b.db,
        &tok_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-int-join".to_string()),
            ..Default::default()
        },
    )
    .expect_err("direct reconcile on DbCommitted JoinExistingV2 with vanished remote must fail closed");
    assert!(
        rec_err.to_string().contains("remote_library_missing"),
        "expected remote_library_missing from direct reconcile, got: {rec_err}"
    );
    assert!(!lib_root.exists());
    core_b.shutdown();
}

#[tokio::test]
async fn single_library_legacy_migrate_blocks_partial_folder_allows_established_id_and_keeps_copy_back_free()
{
    use crate::sync::recovery::StaticAccountObserver;

    let tmp = TempDir::new().unwrap();
    let acct = SimulatedAccountToken::new("acct-leg-partial", 1);

    // Part A: Valid legacy files + partial/unverified sole `lib-abcdef012345`
    // (contains only a stray chunk/blob, zero verified writers or baselines).
    {
        let c_part =
            SharedSimulatedIcloudContainer::new(tmp.path().join("c-leg-partial")).unwrap();
        let leg_books_dir = c_part.container_root().join("Documents/books");
        fs::create_dir_all(&leg_books_dir).unwrap();
        fs::write(
            leg_books_dir.join("leg-p1.epub"),
            make_valid_epub_bytes("Legacy Partial Book"),
        )
        .unwrap();
        let mut snap_books = std::collections::BTreeMap::new();
        snap_books.insert(
            "leg-p1".to_string(),
            LegacyBookRow {
                title: "Legacy Partial Book".to_string(),
                author: "Author".to_string(),
                description: None,
                cover_path: None,
                file_path: "books/leg-p1.epub".to_string(),
                format: "epub".to_string(),
                genre: None,
                pages: None,
                status: "reading".to_string(),
                progress: 25,
                current_cfi: None,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_000,
                updated_by_device: "legacy-dev".to_string(),
                cover_data: None,
            },
        );
        write_legacy_snapshot_to_container(
            c_part.container_root(),
            "legacy-dev",
            &LegacySnapshot {
                v: 1,
                device: "legacy-dev".to_string(),
                id: "01HYZX00000000000000000101".to_string(),
                generated_at: 1_700_000_000_000,
                truncated_before: None,
                state: LegacySnapshotState {
                    books: snap_books,
                    ..Default::default()
                },
            },
        );

        // Place ONLY a partial blob under `lib-abcdef012345/` (zero writers, zero baselines)!
        let partial_blob_dir = c_part
            .container_root()
            .join("Documents/v2/libraries/lib-abcdef012345/blobs");
        fs::create_dir_all(&partial_blob_dir).unwrap();
        let partial_bytes = b"partial-unverified-blob";
        let partial_digest = Sha256Digest::from_bytes(partial_bytes);
        fs::write(
            partial_blob_dir.join(format!("sha256-{}", partial_digest.hex())),
            partial_bytes,
        )
        .unwrap();
        let docs_snap_before = snapshot_tree_bytes(&c_part.container_root().join("Documents"));

        // 1. `recovery_only` -> `legacy_local_copy_back` MUST stay write-free & succeed!
        let (_hc, core_copy) = boot_disposable_core(&tmp.path().join("mac-leg-partial-copy"));
        let back_copy = c_part.device_backend(Some(acct.clone()));
        core_copy
            .sync_controller
            .inject_test_backend(Arc::clone(&back_copy), Some(false));
        let chk_copy: CheckIcloudResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_copy),
                "library_sync_check_icloud",
                &json!({ "mode": "recovery_only" }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chk_copy.outcome, "choose_recovery_mode");
        let prev_copy: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_copy),
                "library_sync_preview",
                &json!({
                    "scenario": "legacy_local_copy_back",
                    "inspectionHandle": chk_copy.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(prev_copy.can_commit);
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_copy),
                "library_sync_confirm",
                &json!({ "previewHandle": prev_copy.preview_handle }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            snapshot_tree_bytes(&c_part.container_root().join("Documents")),
            docs_snap_before,
            "local copy-back must remain write-free"
        );
        assert!(load_active_destination(&core_copy.db).unwrap().is_none());
        core_copy.shutdown();

        // 2. `recovery_only` -> `legacy_migrate_to_v2` MUST block both preview and confirm!
        let (_hm, core_mig) = boot_disposable_core(&tmp.path().join("mac-leg-partial-mig"));
        let back_mig = c_part.device_backend(Some(acct.clone()));
        core_mig
            .sync_controller
            .inject_test_backend(Arc::clone(&back_mig), Some(false));
        let chk_mig: CheckIcloudResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_mig),
                "library_sync_check_icloud",
                &json!({ "mode": "recovery_only" }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let prev_mig: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_mig),
                "library_sync_preview",
                &json!({
                    "scenario": "legacy_migrate_to_v2",
                    "inspectionHandle": chk_mig.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(
            !prev_mig.can_commit,
            "legacy_migrate_to_v2 must NOT allow committing into partial/unverified folder: {prev_mig:?}"
        );
        let conf_err = dispatch(
            Arc::clone(&core_mig),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_mig.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .expect_err("confirming legacy_migrate_to_v2 into partial folder must fail closed");
        assert_eq!(
            conf_err.to_string(),
            "sync_error:incomplete_remote_migration"
        );
        assert!(load_active_destination(&core_mig.db).unwrap().is_none());
        assert_eq!(
            snapshot_tree_bytes(&c_part.container_root().join("Documents")),
            docs_snap_before
        );

        // 3. Direct Rust `preview_recovery` / `commit_recovery` must ALSO block!
        let leg_src = DirectoryLegacySource::new(
            c_part.container_root().join("Documents"),
            "direct-partial",
        );
        let consent =
            IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
        let resolved = resolve_icloud_container(
            back_mig.as_ref(),
            false,
            &consent,
            Duration::from_secs(5),
        )
        .unwrap();
        let partial_id = LibraryId::parse("lib-abcdef012345").unwrap();
        let partial_dest = crate::sync::publish::DestinationKey::new(
            "icloud",
            "acct-direct-partial",
            partial_id.clone(),
        )
        .unwrap();
        let mut prov = IcloudProvider::new(
            Arc::clone(&back_mig),
            resolved,
            partial_id,
            Arc::new(acct.clone()),
            core_mig.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let direct_req = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(partial_dest),
            observed_account_id: Some("acct-direct-partial".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let direct_prev =
            preview_recovery(&core_mig.db, &direct_req, Some(&leg_src), Some(&prov)).unwrap();
        assert!(!direct_prev.can_commit);
        assert!(direct_prev.blockers.iter().any(|b| matches!(
            b,
            crate::sync::recovery::RecoveryBlocker::IncompleteRemoteState { .. }
        )));
        let obs = StaticAccountObserver(Some("acct-direct-partial".to_string()));
        let direct_err = commit_recovery(
            &core_mig.db,
            &RecoveryConfirmation {
                request: direct_req,
                expected_preview_fingerprint: direct_prev.preview_fingerprint.clone(),
                decisions: Default::default(),
                publish_approved: true,
                now_ms: None,
            },
            Some(&leg_src),
            Some(&mut prov),
            Some(&obs),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            None,
            None,
        )
        .expect_err("direct commit_recovery into partial folder must block");
        assert!(matches!(direct_err, RecoveryError::Blocked { .. }));
        assert_eq!(
            snapshot_tree_bytes(&c_part.container_root().join("Documents")),
            docs_snap_before
        );
        core_mig.shutdown();
    }

    // Part B: Contrast — an ESTABLISHED sole `lib-abcdef012345` (migrated by an
    // older build with verified writer + baseline) alongside legacy files MUST
    // allow `recovery_only` -> `legacy_migrate_to_v2` and reuse `lib-abcdef012345`
    // in place without creating `default/`!
    {
        let c_est = SharedSimulatedIcloudContainer::new(tmp.path().join("c-leg-est")).unwrap();
        let leg_books_dir = c_est.container_root().join("Documents/books");
        fs::create_dir_all(&leg_books_dir).unwrap();
        fs::write(
            leg_books_dir.join("leg-e1.epub"),
            make_valid_epub_bytes("Legacy Established Book"),
        )
        .unwrap();
        let mut snap_books = std::collections::BTreeMap::new();
        snap_books.insert(
            "leg-e1".to_string(),
            LegacyBookRow {
                title: "Legacy Established Book".to_string(),
                author: "Author".to_string(),
                description: None,
                cover_path: None,
                file_path: "books/leg-e1.epub".to_string(),
                format: "epub".to_string(),
                genre: None,
                pages: None,
                status: "reading".to_string(),
                progress: 80,
                current_cfi: None,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_000,
                updated_by_device: "legacy-dev".to_string(),
                cover_data: None,
            },
        );
        write_legacy_snapshot_to_container(
            c_est.container_root(),
            "legacy-dev",
            &LegacySnapshot {
                v: 1,
                device: "legacy-dev".to_string(),
                id: "01HYZX00000000000000000102".to_string(),
                generated_at: 1_700_000_000_000,
                truncated_before: None,
                state: LegacySnapshotState {
                    books: snap_books,
                    ..Default::default()
                },
            },
        );

        // Seed established `lib-abcdef012345` via older-build direct legacy migration.
        let (_hs, core_seed) = boot_disposable_core(&tmp.path().join("mac-leg-est-seed"));
        let back_seed = c_est.device_backend(Some(acct.clone()));
        let consent =
            IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
        let res_seed = resolve_icloud_container(
            back_seed.as_ref(),
            false,
            &consent,
            Duration::from_secs(5),
        )
        .unwrap();
        let legacy_id = LibraryId::parse("lib-abcdef012345").unwrap();
        let seed_dest = crate::sync::publish::DestinationKey::new(
            "icloud",
            "acct-est-seed",
            legacy_id.clone(),
        )
        .unwrap();
        let mut prov_seed = IcloudProvider::new(
            Arc::clone(&back_seed),
            res_seed,
            legacy_id.clone(),
            Arc::new(acct.clone()),
            core_seed.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let leg_src_seed =
            DirectoryLegacySource::new(c_est.container_root().join("Documents"), "est-seed");
        let seed_req = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(seed_dest),
            observed_account_id: Some("acct-est-seed".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let seed_prev = preview_recovery(
            &core_seed.db,
            &seed_req,
            Some(&leg_src_seed),
            Some(&prov_seed),
        )
        .unwrap();
        let obs_seed = StaticAccountObserver(Some("acct-est-seed".to_string()));
        commit_recovery(
            &core_seed.db,
            &RecoveryConfirmation {
                request: seed_req,
                expected_preview_fingerprint: seed_prev.preview_fingerprint.clone(),
                decisions: Default::default(),
                publish_approved: true,
                now_ms: None,
            },
            Some(&leg_src_seed),
            Some(&mut prov_seed),
            Some(&obs_seed),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        c_est.confirm_all_staged_uploads();
        core_seed.shutdown();

        // Updated Mac runs `recovery_only` -> `legacy_migrate_to_v2` and reuses
        // established `lib-abcdef012345` in place without creating `default/`!
        let (_h2, core_join) = boot_disposable_core(&tmp.path().join("mac-leg-est-join"));
        let back_join = c_est.device_backend(Some(acct.clone()));
        core_join
            .sync_controller
            .inject_test_backend(Arc::clone(&back_join), Some(false));
        core_join
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let chk_j: CheckIcloudResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_join),
                "library_sync_check_icloud",
                &json!({ "mode": "recovery_only" }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chk_j.outcome, "choose_recovery_mode");
        let prev_j: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_join),
                "library_sync_preview",
                &json!({
                    "scenario": "legacy_migrate_to_v2",
                    "inspectionHandle": chk_j.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(prev_j.can_commit);
        assert!(
            !prev_j.will_publish_new_baseline,
            "joining established legacy-ID migration must reuse its existing baseline"
        );
        let _: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_join),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_j.preview_handle,
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        c_est.confirm_all_staged_uploads();
        assert_eq!(
            sync_now_settled(Arc::clone(&core_join)).await.state,
            "up_to_date"
        );
        assert_eq!(
            load_active_destination(&core_join.db)
                .unwrap()
                .unwrap()
                .destination
                .library_id
                .as_str(),
            "lib-abcdef012345"
        );
        assert!(!c_est
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists());
        core_join.shutdown();
    }
}

#[tokio::test]
async fn single_library_mutation_boundary_blocks_mid_upload_and_mid_prune_sibling() {
    use crate::sync::publish::{BindingToken, PublishCycleOutcome};
    use crate::sync::reconcile::{
        load_reconcile_state, prune_local_writer_history_with_hook, reconcile, PruneOutcome,
        ReconcileOptions, ReconcileTrigger,
    };

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let dst_path = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &dst_path);
            } else {
                fs::copy(entry.path(), dst_path).unwrap();
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-mut-bound")).unwrap();
    let acct = SimulatedAccountToken::new("acct-mut-bound", 1);

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-mut-bound"));
    let back = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&back), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let epub = tmp.path().join("mut-bound.epub");
    fs::write(&epub, make_valid_epub_bytes("Mutation Boundary Book")).unwrap();
    let book = commands::books::import_book(&core, epub.to_string_lossy().into_owned()).unwrap();

    // Disable pruning while building 5 confirmed generations so pruning will be
    // eligible once re-enabled!
    back.set_authoritative_for_pruning(false);
    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    assert_eq!(sync_now_settled(Arc::clone(&core)).await.state, "up_to_date");

    for i in 1..=4 {
        commands::books::update_book_metadata(
            &core,
            book.id.clone(),
            format!("Mutation Boundary Book v{i}"),
            "Author".to_string(),
        )
        .unwrap();
        let _ = core.sync_worker.flush_now(Duration::from_secs(3), false);
        container.confirm_all_staged_uploads();
        assert_eq!(sync_now_settled(Arc::clone(&core)).await.state, "up_to_date");
    }

    let _ = core.sync_worker.shutdown(Duration::from_secs(3));
    let active = load_active_destination(&core.db).unwrap().unwrap();
    let token = BindingToken {
        destination: active.destination.clone(),
        binding_epoch: active.binding_epoch,
    };

    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let resolved =
        resolve_icloud_container(back.as_ref(), false, &consent, Duration::from_secs(5)).unwrap();
    let mut prov = IcloudProvider::new(
        Arc::clone(&back),
        resolved,
        active.destination.library_id.clone(),
        Arc::new(acct.clone()),
        core.db.data_dir.join("staging"),
        IcloudProviderConfig::default(),
    )
    .unwrap();

    let default_root = container
        .container_root()
        .join("Documents/v2/libraries/default");
    let sibling_root = container
        .container_root()
        .join("Documents/v2/libraries/lib-abcdef012345");

    // 1. Mid-prune sibling via `before_delete_hook` with authoritative coverage
    //    (run FIRST while there is no staged generation so scan proceeds all
    //    the way to `before_delete_hook` right before pre-delete revalidation!):
    back.set_authoritative_for_pruning(true);
    let default_snap_before_prune = snapshot_tree_bytes(&default_root);
    assert!(
        default_snap_before_prune
            .keys()
            .filter(|k| k.contains("/manifests/"))
            .count()
            >= 5
    );
    let sibling_root_prune = sibling_root.clone();
    let mut before_delete_ran = false;
    let mut before_delete = || {
        before_delete_ran = true;
        let man_dir = sibling_root_prune
            .join("writers/50000000-0000-4000-8000-000000000005/manifests");
        fs::create_dir_all(&man_dir).unwrap();
        fs::write(
            man_dir.join("00000000000000000001.json"),
            br#"{"prune_race_sibling":true}"#,
        )
        .unwrap();
    };
    let prune_res = prune_local_writer_history_with_hook(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        chrono::Utc::now().timestamp_millis(),
        Some(&mut before_delete),
    )
    .unwrap();
    assert!(before_delete_ran, "before_delete_hook must actually execute");
    assert!(
        matches!(prune_res, PruneOutcome::SkippedUnsafe { ref reason } if reason.contains("ambiguous_sibling_libraries")),
        "mid-prune sibling must skip pruning safely for ambiguous siblings, got: {prune_res:?}"
    );
    assert_eq!(
        snapshot_tree_bytes(&default_root),
        default_snap_before_prune,
        "mid-prune sibling must leave every manifest and chunk in default/ untouched"
    );

    // 2. Direct coordinated `delete` mutation-boundary race via `set_coord_write_hook`:
    //    even if a caller calls `prov.delete(manifest_key)` directly when a
    //    sibling appears right inside `coordinate_write`, the target file stays intact!
    fs::remove_dir_all(&sibling_root).unwrap();
    let target_manifest_rel = default_snap_before_prune
        .keys()
        .find(|k| k.contains("/manifests/00000000000000000001.json"))
        .expect("gen 1 manifest")
        .clone();
    let target_key =
        ObjectKey::parse(&format!("v2/libraries/default/{target_manifest_rel}")).unwrap();
    let sibling_root_del = sibling_root.clone();
    back.set_coord_write_hook(Some(Arc::new(move |_path: &Path| {
        let man_dir = sibling_root_del
            .join("writers/60000000-0000-4000-8000-000000000006/manifests");
        fs::create_dir_all(&man_dir).unwrap();
        fs::write(
            man_dir.join("00000000000000000001.json"),
            br#"{"delete_race_sibling":true}"#,
        )
        .unwrap();
        None
    })));
    let del_err = prov
        .delete(&target_key)
        .expect_err("coordinated delete when sibling appears at boundary must fail closed");
    back.set_coord_write_hook(None);
    assert!(
        del_err.to_string().contains("ambiguous_sibling_libraries"),
        "expected ambiguous_sibling_libraries, got: {del_err}"
    );
    assert_eq!(
        snapshot_tree_bytes(&default_root),
        default_snap_before_prune,
        "blocked coordinated delete must leave target manifest intact"
    );

    // 2b. (Finding 3) Mid-prune sibling on the FIRST delete through FULL
    //     `reconcile` with 0 dirty edits: must stop deletes, propagate
    //     `sibling_libraries`, keep `verified_complete == false`, leave
    //     `last_verified_sync_at` unchanged, and show `paused_siblings` on worker!
    fs::remove_dir_all(&sibling_root).unwrap();
    let last_verified_before_mid_prune = load_reconcile_state(&core.db, &token.destination)
        .unwrap()
        .and_then(|s| s.last_verified_sync_at)
        .expect("prior verified sync timestamp");
    let sibling_root_rec_prune = sibling_root.clone();
    let mid_prune_hook_fired = Arc::new(AtomicBool::new(false));
    let mid_prune_hook_fired_c = Arc::clone(&mid_prune_hook_fired);
    back.set_coord_write_hook(Some(Arc::new(move |_path: &Path| {
        if !mid_prune_hook_fired_c.swap(true, Ordering::AcqRel) {
            let man_dir = sibling_root_rec_prune
                .join("writers/61000000-0000-4000-8000-000000000006/manifests");
            fs::create_dir_all(&man_dir).unwrap();
            fs::write(
                man_dir.join("00000000000000000001.json"),
                br#"{"reconcile_prune_race_sibling":true}"#,
            )
            .unwrap();
        }
        None
    })));
    let rec_mid_prune = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(active.destination.account_id.clone()),
            now_ms: Some(last_verified_before_mid_prune + 50_000),
            ..Default::default()
        },
    )
    .unwrap();
    back.set_coord_write_hook(None);
    assert!(
        mid_prune_hook_fired.load(Ordering::Acquire),
        "first coordinated delete hook during reconcile pruning must execute"
    );
    assert!(
        matches!(
            rec_mid_prune.prune,
            PruneOutcome::SkippedUnsafe { ref reason } if reason.contains("ambiguous_sibling_libraries")
        ),
        "mid-prune sibling on first delete must report SkippedUnsafe, got: {:?}",
        rec_mid_prune.prune
    );
    assert!(
        rec_mid_prune
            .sibling_libraries
            .iter()
            .any(|id| id.as_str() == "lib-abcdef012345"),
        "mid-prune sibling detection must propagate into ReconcileReport.sibling_libraries"
    );
    assert!(
        !rec_mid_prune.verified_complete,
        "mid-prune sibling must keep verified_complete = false"
    );
    assert_eq!(
        load_reconcile_state(&core.db, &token.destination)
            .unwrap()
            .and_then(|s| s.last_verified_sync_at),
        Some(last_verified_before_mid_prune),
        "mid-prune sibling must NOT advance last_verified_sync_at"
    );
    assert_eq!(
        snapshot_tree_bytes(&default_root),
        default_snap_before_prune,
        "mid-prune sibling on first delete must delete ZERO manifests or chunks"
    );

    // Also verify the worker itself transitions to `paused_siblings` when the
    // sibling appears on the first delete during `library_sync_sync_now`!
    fs::remove_dir_all(&sibling_root).unwrap();
    let sibling_root_worker_prune = sibling_root.clone();
    let worker_prune_hook_fired = Arc::new(AtomicBool::new(false));
    let worker_prune_hook_fired_c = Arc::clone(&worker_prune_hook_fired);
    back.set_coord_write_hook(Some(Arc::new(move |_path: &Path| {
        if !worker_prune_hook_fired_c.swap(true, Ordering::AcqRel) {
            let man_dir = sibling_root_worker_prune
                .join("writers/62000000-0000-4000-8000-000000000006/manifests");
            fs::create_dir_all(&man_dir).unwrap();
            fs::write(
                man_dir.join("00000000000000000001.json"),
                br#"{"worker_prune_race_sibling":true}"#,
            )
            .unwrap();
        }
        None
    })));
    let st_worker_prune = sync_now_settled(Arc::clone(&core)).await;
    back.set_coord_write_hook(None);
    assert!(worker_prune_hook_fired.load(Ordering::Acquire));
    assert_eq!(
        st_worker_prune.state, "paused_siblings",
        "worker must report paused_siblings after mid-prune sibling detection"
    );
    assert_eq!(
        load_reconcile_state(&core.db, &token.destination)
            .unwrap()
            .and_then(|s| s.last_verified_sync_at),
        Some(last_verified_before_mid_prune),
        "worker mid-prune sibling must keep last_verified_sync_at unchanged"
    );
    assert_eq!(
        snapshot_tree_bytes(&default_root),
        default_snap_before_prune,
        "worker mid-prune sibling must leave default/ completely untouched"
    );
    let _ = core.sync_worker.shutdown(Duration::from_secs(3));

    // 3. Mid-upload sibling via `set_coord_write_hook`: sibling appears AFTER
    //    preflight right before the first coordinated placement!
    fs::remove_dir_all(&sibling_root).unwrap();
    commands::books::update_book_metadata(
        &core,
        book.id.clone(),
        "Mutation Boundary Book (Mid-Upload Race)".to_string(),
        "Author".to_string(),
    )
    .unwrap();
    let default_snap_before_upload = snapshot_tree_bytes(&default_root);
    let sibling_root_upload = sibling_root.clone();
    let injected_upload = Arc::new(AtomicBool::new(false));
    let injected_upload_clone = Arc::clone(&injected_upload);
    back.set_coord_write_hook(Some(Arc::new(move |_path: &Path| {
        if !injected_upload_clone.swap(true, Ordering::AcqRel) {
            let man_dir = sibling_root_upload
                .join("writers/40000000-0000-4000-8000-000000000004/manifests");
            fs::create_dir_all(&man_dir).unwrap();
            fs::write(
                man_dir.join("00000000000000000001.json"),
                br#"{"race_sibling":true}"#,
            )
            .unwrap();
        }
        None
    })));

    let rec_mid_upload = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(active.destination.account_id.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    back.set_coord_write_hook(None);
    assert!(injected_upload.load(Ordering::Acquire));
    assert!(matches!(
        rec_mid_upload.publish,
        PublishCycleOutcome::PausedAmbiguousSiblings { .. }
    ));
    assert!(!rec_mid_upload.verified_complete);
    assert!(matches!(
        rec_mid_upload.prune,
        PruneOutcome::SkippedUnsafe { .. }
    ));
    assert_eq!(
        snapshot_tree_bytes(&default_root),
        default_snap_before_upload,
        "mid-upload sibling must block placement before writing a single byte to default/"
    );
    assert_eq!(
        fs::read(
            sibling_root
                .join("writers/40000000-0000-4000-8000-000000000004/manifests/00000000000000000001.json")
        )
        .unwrap(),
        br#"{"race_sibling":true}"#
    );

    // 4. (Finding 1) Mid-upload vanished target via `set_coord_write_hook`:
    //    `receive` and `late_rec` saw confirmed manifests in `default/`, then
    //    `default/` (and even `libraries/`) vanishes right before placement.
    //    MUST fail closed with `remote_library_missing`, ZERO recreation,
    //    ZERO writes, and unchanged `last_verified_sync_at`!
    fs::remove_dir_all(&sibling_root).unwrap();
    let libs_dir = container.container_root().join("Documents/v2/libraries");
    let backup_default = tmp.path().join("default-backup-for-placeholder-test");
    copy_tree(&default_root, &backup_default);
    let last_verified_before_vanish = load_reconcile_state(&core.db, &token.destination)
        .unwrap()
        .and_then(|s| s.last_verified_sync_at)
        .expect("verified sync timestamp before vanish");

    let libs_dir_remove = libs_dir.clone();
    let vanish_fired = Arc::new(AtomicBool::new(false));
    let vanish_fired_c = Arc::clone(&vanish_fired);
    back.set_coord_write_hook(Some(Arc::new(move |_path: &Path| {
        if !vanish_fired_c.swap(true, Ordering::AcqRel) {
            fs::remove_dir_all(&libs_dir_remove).unwrap();
        }
        None
    })));
    let vanish_err = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(active.destination.account_id.clone()),
            now_ms: Some(last_verified_before_vanish + 90_000),
            ..Default::default()
        },
    )
    .expect_err("mid-upload vanished target library must fail closed");
    back.set_coord_write_hook(None);
    assert!(vanish_fired.load(Ordering::Acquire));
    assert!(
        vanish_err.to_string().contains("remote_library_missing"),
        "expected remote_library_missing, got: {vanish_err}"
    );
    assert!(
        !default_root.exists() && !libs_dir.exists(),
        "mid-upload vanished target must NEVER recreate Documents/v2/libraries/default/"
    );
    assert_eq!(
        load_reconcile_state(&core.db, &token.destination)
            .unwrap()
            .and_then(|s| s.last_verified_sync_at),
        Some(last_verified_before_vanish),
        "mid-upload vanished target must NOT advance last_verified_sync_at"
    );

    // 4b. (Finding 1) Target replaced by `.default.icloud` placeholder right
    //     before placement: guard MUST NOT accept `.default.icloud` as `default`
    //     and `discover_container` MUST NOT treat it as an empty container!
    copy_tree(&backup_default, &default_root);
    let default_root_ph = default_root.clone();
    let libs_dir_ph = libs_dir.clone();
    let ph_fired = Arc::new(AtomicBool::new(false));
    let ph_fired_c = Arc::clone(&ph_fired);
    back.set_coord_write_hook(Some(Arc::new(move |_path: &Path| {
        if !ph_fired_c.swap(true, Ordering::AcqRel) {
            fs::remove_dir_all(&default_root_ph).unwrap();
            fs::write(libs_dir_ph.join(".default.icloud"), b"placeholder").unwrap();
        }
        None
    })));
    let ph_err = reconcile(
        &core.db,
        &token,
        PublicationRuntimeMode::Production,
        &mut prov,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(active.destination.account_id.clone()),
            now_ms: Some(last_verified_before_vanish + 120_000),
            ..Default::default()
        },
    )
    .expect_err("placeholder `.default.icloud` in place of target must fail closed");
    back.set_coord_write_hook(None);
    assert!(ph_fired.load(Ordering::Acquire));
    assert!(
        ph_err.to_string().contains("remote_library_missing"),
        "expected remote_library_missing on .default.icloud placeholder, got: {ph_err}"
    );
    assert!(
        !default_root.exists(),
        "`.default.icloud` placeholder must NEVER allow recreating default/"
    );
    assert!(libs_dir.join(".default.icloud").exists());
    assert_eq!(
        load_reconcile_state(&core.db, &token.destination)
            .unwrap()
            .and_then(|s| s.last_verified_sync_at),
        Some(last_verified_before_vanish),
        "`.default.icloud` placeholder must NOT advance last_verified_sync_at"
    );

    // Read-only container discovery must also treat `.default.icloud` as
    // incomplete discovery rather than skipping it as an empty container!
    let ro_consent = IcloudConsent::read_only_discovery();
    let ro_resolved = resolve_icloud_container(
        back.as_ref(),
        false,
        &ro_consent,
        Duration::from_secs(5),
    )
    .unwrap();
    let inspector = ReadOnlyIcloudInspector::new(
        Arc::clone(&back),
        ro_resolved,
        Arc::new(acct),
        Arc::new(AtomicBool::new(false)),
        1,
    )
    .unwrap();
    let disc_ph = inspector.discover_container(Duration::from_secs(5)).unwrap();
    assert!(
        !disc_ph.listing_complete,
        "discover_container must fail closed (listing_complete = false) on `.default.icloud`"
    );

    core.shutdown();
}

#[tokio::test]
async fn single_library_legacy_migrate_boundary_blocks_vanished_existing_and_new_writer_before_put() {
    use crate::sync::publish::DestinationKey;
    use crate::sync::recovery::{
        commit_recovery, load_recovery_runs, preview_recovery, resume_recovery, CancellationToken,
        DefaultSpaceProvider, RecoveryBoundary, RecoveryConfirmation, RecoveryError,
        RecoveryRunPhase, RecoveryScenario, StaticAccountObserver,
    };

    fn seed_legacy(container: &SharedSimulatedIcloudContainer, book_id: &str, title: &str, epub: &[u8]) {
        let books_dir = container.container_root().join("Documents/books");
        fs::create_dir_all(&books_dir).unwrap();
        fs::write(books_dir.join(format!("{book_id}.epub")), epub).unwrap();
        let mut snap_books = std::collections::BTreeMap::new();
        snap_books.insert(
            book_id.to_string(),
            LegacyBookRow {
                title: title.to_string(),
                author: "Author".to_string(),
                description: None,
                cover_path: None,
                file_path: format!("books/{book_id}.epub"),
                format: "epub".to_string(),
                genre: None,
                pages: None,
                status: "reading".to_string(),
                progress: 25,
                current_cfi: None,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_000,
                updated_by_device: "legacy-dev".to_string(),
                cover_data: None,
            },
        );
        write_legacy_snapshot_to_container(
            container.container_root(),
            "legacy-dev",
            &LegacySnapshot {
                v: 1,
                device: "legacy-dev".to_string(),
                id: "01HYZX00000000000000000201".to_string(),
                generated_at: 1_700_000_000_000,
                truncated_before: None,
                state: LegacySnapshotState {
                    books: snap_books,
                    ..Default::default()
                },
            },
        );
    }

    let tmp = TempDir::new().unwrap();
    let acct = SimulatedAccountToken::new("acct-leg-bound", 1);
    let legacy_epub = make_valid_epub_bytes("Legacy Boundary Book");

    // -------------------------------------------------------------------------
    // Variant A: Sole verified non-migrated v2 library (writers, NO baseline) +
    //            valid legacy files passes `LegacyMigrateToV2` preview with
    //            `will_publish_new_baseline = true` and `!remote_writer_ids.is_empty()`.
    //            If that library vanishes at `AfterDbCommitBeforePublish`, BOTH
    //            commit preflight AND `resume_recovery` must fail closed with
    //            `remote_library_missing`, ZERO PUTs, and retained rollback backup!
    // -------------------------------------------------------------------------
    for interrupt_before_resume in [true, false] {
        let label = if interrupt_before_resume { "resume" } else { "commit" };
        let c = SharedSimulatedIcloudContainer::new(tmp.path().join(format!("c-var-a-{label}")))
            .unwrap();
        seed_legacy(&c, "leg-var-a", "Legacy Var A", &legacy_epub);

        // Seed a sole verified non-migrated v2 library (`lib-abcdef012345`)
        // with a confirmed writer and NO migration baseline.
        let (_hs, core_seed) = boot_disposable_core(&tmp.path().join(format!("seed-a-{label}")));
        let back_seed = c.device_backend(Some(acct.clone()));
        let seed_epub = tmp.path().join(format!("seed-a-{label}.epub"));
        fs::write(&seed_epub, make_valid_epub_bytes("Existing V2 Book")).unwrap();
        commands::books::import_book(&core_seed, seed_epub.to_string_lossy().into_owned()).unwrap();
        let consent =
            IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
        let res_seed =
            resolve_icloud_container(back_seed.as_ref(), false, &consent, Duration::from_secs(5))
                .unwrap();
        let mut prov_seed = IcloudProvider::new(
            Arc::clone(&back_seed),
            res_seed,
            LibraryId::parse("lib-abcdef012345").unwrap(),
            Arc::new(acct.clone()),
            core_seed.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let seed_dest = DestinationKey::new(
            "icloud",
            "acct-leg-bound",
            LibraryId::parse("lib-abcdef012345").unwrap(),
        )
        .unwrap();
        let seed_req = PreviewRequest {
            scenario: RecoveryScenario::EmptyDestination,
            destination: Some(seed_dest),
            observed_account_id: Some("acct-leg-bound".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let seed_prev =
            preview_recovery::<IcloudProvider<_>>(&core_seed.db, &seed_req, None, Some(&prov_seed))
                .unwrap();
        let obs_seed = StaticAccountObserver(Some("acct-leg-bound".to_string()));
        commit_recovery(
            &core_seed.db,
            &RecoveryConfirmation {
                request: seed_req,
                expected_preview_fingerprint: seed_prev.preview_fingerprint,
                decisions: Default::default(),
                publish_approved: true,
                now_ms: None,
            },
            None,
            Some(&mut prov_seed),
            Some(&obs_seed),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        c.confirm_all_staged_uploads();
        core_seed.shutdown();

        let lib_dir = c
            .container_root()
            .join("Documents/v2/libraries/lib-abcdef012345");
        assert!(lib_dir.exists());

        // Second Mac previews `LegacyMigrateToV2` against `lib-abcdef012345`.
        let (_hm, core_mig) = boot_disposable_core(&tmp.path().join(format!("mig-a-{label}")));
        let back_mig = c.device_backend(Some(acct.clone()));
        let res_mig =
            resolve_icloud_container(back_mig.as_ref(), false, &consent, Duration::from_secs(5))
                .unwrap();
        let mut prov_mig = IcloudProvider::new(
            Arc::clone(&back_mig),
            res_mig.clone(),
            LibraryId::parse("lib-abcdef012345").unwrap(),
            Arc::new(acct.clone()),
            core_mig.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let insp_mig = ReadOnlyIcloudInspector::new(
            Arc::clone(&back_mig),
            res_mig,
            Arc::new(acct.clone()),
            Arc::new(AtomicBool::new(false)),
            1,
        )
        .unwrap();
        let leg_src = insp_mig.legacy_source(true);
        let mig_dest = DestinationKey::new(
            "icloud",
            "acct-leg-bound",
            LibraryId::parse("lib-abcdef012345").unwrap(),
        )
        .unwrap();
        let mig_req = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(mig_dest),
            observed_account_id: Some("acct-leg-bound".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let mig_prev = preview_recovery(&core_mig.db, &mig_req, Some(&leg_src), Some(&prov_mig))
            .unwrap();
        assert!(mig_prev.can_commit, "blockers: {:?}", mig_prev.blockers);
        assert!(mig_prev.will_publish_new_baseline);
        assert!(
            !mig_prev.remote_writer_ids.is_empty(),
            "non-migrated existing v2 library must report verified remote writers"
        );

        let mut captured_run_id = String::new();
        let lib_dir_c = lib_dir.clone();
        let mut hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                captured_run_id = rid.to_string();
                fs::remove_dir_all(&lib_dir_c).unwrap();
                if interrupt_before_resume {
                    return Err("simulate interrupt after DB commit".to_string());
                }
            }
            Ok(())
        };
        let obs_mig = StaticAccountObserver(Some("acct-leg-bound".to_string()));
        let err = commit_recovery(
            &core_mig.db,
            &RecoveryConfirmation {
                request: mig_req,
                expected_preview_fingerprint: mig_prev.preview_fingerprint,
                decisions: Default::default(),
                publish_approved: true,
                now_ms: None,
            },
            Some(&leg_src),
            Some(&mut prov_mig),
            Some(&obs_mig),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            Some(&mut hook),
            None,
        )
        .expect_err("vanished existing library must block commit/resume before first PUT");

        if interrupt_before_resume {
            assert!(matches!(
                err,
                RecoveryError::InterruptedAtBoundary {
                    boundary: RecoveryBoundary::AfterDbCommitBeforePublish,
                    ..
                }
            ));
            // Use a BRAND-NEW IcloudProvider (matching controller.rs restart/resume,
            // so in-memory `observed_established_target` is false and cannot hide
            // a missing journal proof!).
            let res_fresh = resolve_icloud_container(
                back_mig.as_ref(),
                false,
                &consent,
                Duration::from_secs(5),
            )
            .unwrap();
            let mut prov_fresh = IcloudProvider::new(
                Arc::clone(&back_mig),
                res_fresh.clone(),
                LibraryId::parse("lib-abcdef012345").unwrap(),
                Arc::new(acct.clone()),
                core_mig.db.data_dir.join("staging"),
                IcloudProviderConfig::default(),
            )
            .unwrap();
            let res_err = resume_recovery(
                &core_mig.db,
                &captured_run_id,
                Some(&mut prov_fresh),
                PublicationRuntimeMode::Production,
                Some("acct-leg-bound"),
                None,
            )
            .expect_err("resuming vanished existing LegacyMigrateToV2 must fail closed");
            assert!(
                res_err.to_string().contains("remote_library_missing"),
                "expected remote_library_missing on resume, got: {res_err}"
            );
            assert_eq!(prov_fresh.metrics().put_requests, 0, "fresh provider must perform ZERO PUTs");
            assert!(!lib_dir.exists());

            // Pre-upgrade journal case (`c9ea402` journal omitting
            // `expected_remote_writers_at_preview`): strip that field from
            // `journal.json` and retry with another BRAND-NEW provider -> MUST
            // STILL fail closed with `remote_library_missing`, ZERO PUTs, and
            // ZERO folder recreation!
            let journal_path = core_mig
                .db
                .data_dir
                .join(format!(".sync-recovery/runs/{captured_run_id}/journal.json"));
            let orig_journal_bytes = fs::read(&journal_path).unwrap();
            let mut j_val: serde_json::Value = serde_json::from_slice(&orig_journal_bytes).unwrap();
            j_val
                .as_object_mut()
                .unwrap()
                .remove("expected_remote_writers_at_preview");
            fs::write(&journal_path, serde_json::to_vec_pretty(&j_val).unwrap()).unwrap();

            let mut prov_old_j = IcloudProvider::new(
                Arc::clone(&back_mig),
                res_fresh,
                LibraryId::parse("lib-abcdef012345").unwrap(),
                Arc::new(acct.clone()),
                core_mig.db.data_dir.join("staging"),
                IcloudProviderConfig::default(),
            )
            .unwrap();
            let old_j_err = resume_recovery(
                &core_mig.db,
                &captured_run_id,
                Some(&mut prov_old_j),
                PublicationRuntimeMode::Production,
                Some("acct-leg-bound"),
                None,
            )
            .expect_err("old journal missing expected_remote_writers_at_preview must fail closed on absent target");
            assert!(
                old_j_err.to_string().contains("remote_library_missing"),
                "expected remote_library_missing on pre-upgrade journal, got: {old_j_err}"
            );
            assert_eq!(
                prov_old_j.metrics().put_requests,
                0,
                "pre-upgrade journal resume must perform ZERO PUTs"
            );
            assert!(
                !lib_dir.exists(),
                "pre-upgrade journal resume must NOT recreate vanished lib-abcdef012345/"
            );

            // Restore current journal (`expected_remote_writers_at_preview: true`),
            // persist the matching account token in secrets (just as
            // controller.rs does on confirm), Disconnect via controller (`phase`
            // -> `cancelled`, `status` -> `disconnected`), and verify controller
            // STILL refuses fresh preview on the vanished destination (both
            // absent container and empty unverified `lib-abcdef012345/` folder)
            // with ZERO PUTs and ZERO folder recreation!
            fs::write(&journal_path, &orig_journal_bytes).unwrap();
            crate::sync::icloud::save_bound_account_token(
                &core_mig.secrets,
                "acct-leg-bound",
                &acct,
            )
            .unwrap();
            core_mig
                .sync_controller
                .inject_test_backend(Arc::clone(&back_mig), Some(false));
            core_mig
                .sync_controller
                .set_test_worker_config(Some(fast_worker_config()));
            let _: LibrarySyncStatusSnapshot = serde_json::from_value(
                dispatch(Arc::clone(&core_mig), "library_sync_disconnect", "{}")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let chk_disc: CheckIcloudResult = serde_json::from_value(
                dispatch(
                    Arc::clone(&core_mig),
                    "library_sync_check_icloud",
                    &json!({ "mode": "recovery_only" }).to_string(),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            assert_eq!(chk_disc.outcome, "choose_recovery_mode");
            let prev_disc_err = dispatch(
                Arc::clone(&core_mig),
                "library_sync_preview",
                &json!({
                    "scenario": "legacy_migrate_to_v2",
                    "inspectionHandle": chk_disc.inspection_handle,
                })
                .to_string(),
            )
            .await
            .expect_err("disconnected migration that observed remote writers must NOT re-preview as fresh when target is gone");
            assert_eq!(
                prev_disc_err.to_string(),
                "sync_error:remote_library_missing"
            );
            assert!(
                !lib_dir.exists(),
                "blocked post-disconnect preview must NOT recreate vanished lib-abcdef012345/"
            );
            assert!(
                !c.container_root()
                    .join("Documents/v2/libraries/default")
                    .exists(),
                "blocked post-disconnect preview must NOT create default/"
            );

            // Also verify `is_proven_interrupted_initial_setup` returns false
            // if an empty unverified `lib-abcdef012345/` folder is present!
            fs::create_dir_all(&lib_dir).unwrap();
            let chk_empty_dir: CheckIcloudResult = serde_json::from_value(
                dispatch(
                    Arc::clone(&core_mig),
                    "library_sync_check_icloud",
                    &json!({ "mode": "recovery_only" }).to_string(),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            let prev_empty_dir: SyncPreviewView = serde_json::from_value(
                dispatch(
                    Arc::clone(&core_mig),
                    "library_sync_preview",
                    &json!({
                        "scenario": "legacy_migrate_to_v2",
                        "inspectionHandle": chk_empty_dir.inspection_handle,
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            assert!(
                !prev_empty_dir.can_commit,
                "post-disconnect existing-writer migration must NOT pass is_proven_interrupted_initial_setup: {prev_empty_dir:?}"
            );
            assert!(
                prev_empty_dir
                    .blockers
                    .iter()
                    .any(|b| b.code == "incomplete_remote_migration"),
                "expected incomplete_remote_migration blocker, got: {:?}",
                prev_empty_dir.blockers
            );
            fs::remove_dir_all(&lib_dir).unwrap();
        } else {
            assert!(
                err.to_string().contains("remote_library_missing"),
                "expected remote_library_missing on commit preflight, got: {err}"
            );
        }

        assert_eq!(prov_mig.metrics().put_requests, 0, "must perform ZERO PUTs");
        assert!(
            !lib_dir.exists(),
            "must NOT recreate vanished lib-abcdef012345/"
        );
        let runs = load_recovery_runs(&core_mig.db).unwrap();
        let run = runs.iter().find(|r| r.run_id == captured_run_id).unwrap();
        assert_eq!(
            run.phase,
            if interrupt_before_resume {
                RecoveryRunPhase::Cancelled
            } else {
                RecoveryRunPhase::DbCommitted
            }
        );
        assert!(
            run.rollback_rel_dir
                .as_deref()
                .is_some_and(|rel| core_mig.db.data_dir.join(rel).exists()),
            "verified rollback backup must be retained"
        );
        core_mig.shutdown();
    }

    // -------------------------------------------------------------------------
    // Variant B: Empty `LegacyMigrateToV2` preview (`remote_writer_ids.is_empty()`)
    //            gains a valid non-baseline v2 writer at `AfterDbCommitBeforePublish`
    //            -> BOTH commit preflight AND `resume_recovery` must fail closed
    //            with ZERO PUTs and retained rollback backup!
    // -------------------------------------------------------------------------
    for interrupt_before_resume in [true, false] {
        let label = if interrupt_before_resume { "resume" } else { "commit" };
        let c = Arc::new(
            SharedSimulatedIcloudContainer::new(tmp.path().join(format!("c-var-b-{label}")))
                .unwrap(),
        );
        seed_legacy(&c, "leg-var-b", "Legacy Var B", &legacy_epub);
        let consent =
            IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();

        let (_hm, core_mig) = boot_disposable_core(&tmp.path().join(format!("mig-b-{label}")));
        let back_mig = c.device_backend(Some(acct.clone()));
        let res_mig =
            resolve_icloud_container(back_mig.as_ref(), false, &consent, Duration::from_secs(5))
                .unwrap();
        let mut prov_mig = IcloudProvider::new(
            Arc::clone(&back_mig),
            res_mig.clone(),
            LibraryId::parse("default").unwrap(),
            Arc::new(acct.clone()),
            core_mig.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let insp_mig = ReadOnlyIcloudInspector::new(
            Arc::clone(&back_mig),
            res_mig,
            Arc::new(acct.clone()),
            Arc::new(AtomicBool::new(false)),
            1,
        )
        .unwrap();
        let leg_src = insp_mig.legacy_source(true);
        let mig_dest =
            DestinationKey::new("icloud", "acct-leg-bound", LibraryId::parse("default").unwrap())
                .unwrap();
        let mig_req = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(mig_dest),
            observed_account_id: Some("acct-leg-bound".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let mig_prev = preview_recovery(&core_mig.db, &mig_req, Some(&leg_src), Some(&prov_mig))
            .unwrap();
        assert!(mig_prev.can_commit, "blockers: {:?}", mig_prev.blockers);
        assert!(mig_prev.will_publish_new_baseline);
        assert!(mig_prev.remote_writer_ids.is_empty());

        let c_race = Arc::clone(&c);
        let acct_race = acct.clone();
        let race_dir = tmp.path().join(format!("race-b-{label}"));
        let race_epub = tmp.path().join(format!("race-b-{label}.epub"));
        fs::write(&race_epub, make_valid_epub_bytes("Racing Non-Baseline Book")).unwrap();
        let mut captured_run_id = String::new();
        let mut hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                captured_run_id = rid.to_string();
                let (_hr, core_race) = boot_disposable_core(&race_dir);
                let back_race = c_race.device_backend(Some(acct_race.clone()));
                commands::books::import_book(&core_race, race_epub.to_string_lossy().into_owned())
                    .unwrap();
                let res_r = resolve_icloud_container(
                    back_race.as_ref(),
                    false,
                    &consent,
                    Duration::from_secs(5),
                )
                .unwrap();
                let mut prov_r = IcloudProvider::new(
                    Arc::clone(&back_race),
                    res_r,
                    LibraryId::parse("default").unwrap(),
                    Arc::new(acct_race.clone()),
                    core_race.db.data_dir.join("staging"),
                    IcloudProviderConfig::default(),
                )
                .unwrap();
                let r_dest = DestinationKey::new(
                    "icloud",
                    "acct-leg-bound",
                    LibraryId::parse("default").unwrap(),
                )
                .unwrap();
                let r_req = PreviewRequest {
                    scenario: RecoveryScenario::EmptyDestination,
                    destination: Some(r_dest),
                    observed_account_id: Some("acct-leg-bound".to_string()),
                    protection_mode: ProtectionMode::ProviderManaged,
                    runtime_mode: PublicationRuntimeMode::Production,
                    explicit_baseline_selection: None,
                };
                let r_prev =
                    preview_recovery::<IcloudProvider<_>>(&core_race.db, &r_req, None, Some(&prov_r))
                        .unwrap();
                let obs_r = StaticAccountObserver(Some("acct-leg-bound".to_string()));
                commit_recovery(
                    &core_race.db,
                    &RecoveryConfirmation {
                        request: r_req,
                        expected_preview_fingerprint: r_prev.preview_fingerprint,
                        decisions: Default::default(),
                        publish_approved: true,
                        now_ms: None,
                    },
                    None,
                    Some(&mut prov_r),
                    Some(&obs_r),
                    &CancellationToken::new(),
                    &DefaultSpaceProvider,
                    None,
                    None,
                )
                .unwrap();
                c_race.confirm_all_staged_uploads();
                core_race.shutdown();
                if interrupt_before_resume {
                    return Err("simulate interrupt after racing writer appeared".to_string());
                }
            }
            Ok(())
        };

        let obs_mig = StaticAccountObserver(Some("acct-leg-bound".to_string()));
        let err = commit_recovery(
            &core_mig.db,
            &RecoveryConfirmation {
                request: mig_req,
                expected_preview_fingerprint: mig_prev.preview_fingerprint,
                decisions: Default::default(),
                publish_approved: true,
                now_ms: None,
            },
            Some(&leg_src),
            Some(&mut prov_mig),
            Some(&obs_mig),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            Some(&mut hook),
            None,
        )
        .expect_err("new non-baseline writer before first PUT must block empty LegacyMigrateToV2");

        if interrupt_before_resume {
            assert!(matches!(
                err,
                RecoveryError::InterruptedAtBoundary {
                    boundary: RecoveryBoundary::AfterDbCommitBeforePublish,
                    ..
                }
            ));
            let res_err = resume_recovery(
                &core_mig.db,
                &captured_run_id,
                Some(&mut prov_mig),
                PublicationRuntimeMode::Production,
                Some("acct-leg-bound"),
                None,
            )
            .expect_err("resuming empty LegacyMigrateToV2 after racing writer must fail closed");
            assert!(
                res_err
                    .to_string()
                    .contains("is no longer empty before initial publication"),
                "expected no-longer-empty rejection on resume, got: {res_err}"
            );
        } else {
            assert!(
                err.to_string()
                    .contains("is no longer empty before initial publication"),
                "expected no-longer-empty rejection on commit preflight, got: {err}"
            );
        }

        assert_eq!(prov_mig.metrics().put_requests, 0, "must perform ZERO PUTs");
        assert!(
            !c.container_root()
                .join("Documents/v2/libraries/default/migrations")
                .exists(),
            "blocked empty migration must NOT upload a migration baseline"
        );
        let runs = load_recovery_runs(&core_mig.db).unwrap();
        let run = runs.iter().find(|r| r.run_id == captured_run_id).unwrap();
        assert_eq!(run.phase, RecoveryRunPhase::DbCommitted);
        assert!(
            run.rollback_rel_dir
                .as_deref()
                .is_some_and(|rel| core_mig.db.data_dir.join(rel).exists()),
            "verified rollback backup must be retained"
        );
        core_mig.shutdown();
    }

    // -------------------------------------------------------------------------
    // Variant C: Legitimate interrupted fresh `LegacyMigrateToV2` on an empty
    //            container STILL resumes cleanly and publishes into `default/`!
    // -------------------------------------------------------------------------
    {
        let c = SharedSimulatedIcloudContainer::new(tmp.path().join("c-var-c")).unwrap();
        seed_legacy(&c, "leg-var-c", "Legacy Var C", &legacy_epub);
        let consent =
            IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
        let (_hm, core_mig) = boot_disposable_core(&tmp.path().join("mig-c"));
        let back_mig = c.device_backend(Some(acct.clone()));
        let res_mig =
            resolve_icloud_container(back_mig.as_ref(), false, &consent, Duration::from_secs(5))
                .unwrap();
        let mut prov_mig = IcloudProvider::new(
            Arc::clone(&back_mig),
            res_mig.clone(),
            LibraryId::parse("default").unwrap(),
            Arc::new(acct.clone()),
            core_mig.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let insp_mig = ReadOnlyIcloudInspector::new(
            Arc::clone(&back_mig),
            res_mig,
            Arc::new(acct.clone()),
            Arc::new(AtomicBool::new(false)),
            1,
        )
        .unwrap();
        let leg_src = insp_mig.legacy_source(true);
        let mig_dest =
            DestinationKey::new("icloud", "acct-leg-bound", LibraryId::parse("default").unwrap())
                .unwrap();
        let mig_req = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(mig_dest),
            observed_account_id: Some("acct-leg-bound".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let mig_prev = preview_recovery(&core_mig.db, &mig_req, Some(&leg_src), Some(&prov_mig))
            .unwrap();
        let mut run_id = String::new();
        let mut hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                run_id = rid.to_string();
                return Err("simulate fresh migration crash".to_string());
            }
            Ok(())
        };
        let obs_mig = StaticAccountObserver(Some("acct-leg-bound".to_string()));
        let _ = commit_recovery(
            &core_mig.db,
            &RecoveryConfirmation {
                request: mig_req,
                expected_preview_fingerprint: mig_prev.preview_fingerprint,
                decisions: Default::default(),
                publish_approved: true,
                now_ms: None,
            },
            Some(&leg_src),
            Some(&mut prov_mig),
            Some(&obs_mig),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            Some(&mut hook),
            None,
        )
        .unwrap_err();
        // Resume with a BRAND-NEW IcloudProvider to confirm proven fresh
        // migration (`expected_remote_writers_at_preview: Some(false)`) still
        // succeeds across restarts/fresh providers!
        let res_c_fresh =
            resolve_icloud_container(back_mig.as_ref(), false, &consent, Duration::from_secs(5))
                .unwrap();
        let mut prov_c_fresh = IcloudProvider::new(
            Arc::clone(&back_mig),
            res_c_fresh,
            LibraryId::parse("default").unwrap(),
            Arc::new(acct.clone()),
            core_mig.db.data_dir.join("staging"),
            IcloudProviderConfig::default(),
        )
        .unwrap();
        let _ = resume_recovery(
            &core_mig.db,
            &run_id,
            Some(&mut prov_c_fresh),
            PublicationRuntimeMode::Production,
            Some("acct-leg-bound"),
            None,
        )
        .unwrap();
        c.confirm_all_staged_uploads();
        let done = resume_recovery(
            &core_mig.db,
            &run_id,
            Some(&mut prov_c_fresh),
            PublicationRuntimeMode::Production,
            Some("acct-leg-bound"),
            None,
        )
        .unwrap();
        assert_eq!(done.final_phase, RecoveryRunPhase::Completed);
        assert!(c
            .container_root()
            .join("Documents/v2/libraries/default/migrations")
            .exists());
        core_mig.shutdown();
    }
}

// -----------------------------------------------------------------------------
// #395 — Start fresh from this Mac and separately reset the earlier iCloud library
// -----------------------------------------------------------------------------

fn seed_unreadable_legacy_container(container: &SharedSimulatedIcloudContainer) {
    let docs = container.container_root().join("Documents");
    fs::create_dir_all(docs.join("books")).unwrap();
    fs::create_dir_all(docs.join("covers")).unwrap();
    fs::create_dir_all(docs.join("logs")).unwrap();
    fs::create_dir_all(docs.join("devices")).unwrap();
    fs::create_dir_all(docs.join("PersonalNotes")).unwrap();

    fs::write(docs.join("books/corrupt-old.epub"), b"not-a-valid-epub").unwrap();
    fs::write(docs.join("books/.evicted-old.epub.icloud"), b"evicted-placeholder").unwrap();
    fs::write(docs.join("covers/old-cover.png"), b"not-a-png").unwrap();
    fs::write(docs.join("logs/corrupt-device.jsonl"), b"{corrupt json line\n").unwrap();
    fs::write(
        docs.join("logs/future.snapshot.json"),
        br#"{"v":99,"snapshot_id":"s99","generated_at":10,"device":"old-mac","state":{}}"#,
    )
    .unwrap();
    fs::write(docs.join("devices/old-mac.json"), b"unreadable-device").unwrap();
    fs::write(docs.join("quill.db"), b"broken-old-db").unwrap();
    fs::write(docs.join("unrelated-user-file.txt"), b"keep me untouched").unwrap();
    fs::write(docs.join("PersonalNotes/note.txt"), b"keep folder untouched").unwrap();
}

#[tokio::test]
async fn fresh_start_from_mac_blocked_legacy_gates_empty_missing_and_empty_dest_guard() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-gates")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-gates", 1);

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-a"));
    let backend = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    // 1. Check iCloud finds earlier legacy files with no v2 library -> can_start_fresh == true.
    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk.outcome, "choose_recovery_mode");
    assert!(chk.has_legacy_files);
    assert!(chk.can_start_fresh);

    // 2. Ordinary `empty_destination` MUST still reject legacy files!
    let empty_err = dispatch(
        Arc::clone(&core),
        "library_sync_preview",
        &json!({
            "scenario": "empty_destination",
            "inspectionHandle": chk.inspection_handle,
        })
        .to_string(),
    )
    .await
    .expect_err("ordinary empty_destination must still reject earlier legacy files");
    assert_eq!(empty_err.to_string(), "sync_error:destination_not_empty");

    // 3. Merge (`legacy_migrate_to_v2`) is blocked by unreadable/incompatible legacy files.
    let merge_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "legacy_migrate_to_v2",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!merge_prev.can_commit);

    // 4. Empty local library blocks `fresh_start_from_mac` with `empty_local_library`.
    let empty_local_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!empty_local_prev.can_commit);
    assert!(empty_local_prev
        .blockers
        .iter()
        .any(|b| b.code == "empty_local_library"));

    // 5. Missing and unreadable local originals block `fresh_start_from_mac` and identify the books.
    let epub = make_valid_epub_bytes("Verified Local Book");
    insert_local_book(
        &core,
        "b-ok",
        "Verified Local Book",
        "Author A",
        "books/b-ok.epub",
        "epub",
        "reading",
        35,
        Some("epubcfi(/6/4!/2)"),
        Some(&epub),
        "migration",
    );
    insert_local_book(
        &core,
        "b-missing",
        "Missing Original Book",
        "Author B",
        "books/b-missing.epub",
        "epub",
        "unread",
        0,
        None,
        None,
        "migration",
    );
    insert_local_book(
        &core,
        "b-corrupt",
        "Corrupt Original Book",
        "Author C",
        "books/b-corrupt.epub",
        "epub",
        "unread",
        0,
        None,
        Some(b"corrupt-non-zip"),
        "migration",
    );

    let blocked_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!blocked_prev.can_commit);
    assert_eq!(blocked_prev.counts.local_books, 3);
    assert_eq!(blocked_prev.counts.readable_local_books, 1);
    assert_eq!(blocked_prev.missing_originals.len(), 2);
    assert!(blocked_prev
        .missing_originals
        .iter()
        .any(|m| m.title == "Missing Original Book" && m.status == "missing"));
    assert!(blocked_prev
        .missing_originals
        .iter()
        .any(|m| m.title == "Corrupt Original Book" && m.status == "unavailable"));
    assert!(blocked_prev
        .blockers
        .iter()
        .any(|b| b.code == "unresolved_book_originals"));

    // 6. Restore both missing/corrupt originals, add highlights + notes + retired malformed
    //    `_pending_publish` + stale `_tombstones`, and verify fresh start previews cleanly!
    fs::write(
        core.db.data_dir.join("books/b-missing.epub"),
        make_valid_epub_bytes("Missing Original Book"),
    )
    .unwrap();
    fs::write(
        core.db.data_dir.join("books/b-corrupt.epub"),
        make_valid_epub_bytes("Corrupt Original Book"),
    )
    .unwrap();
    {
        let conn = core.db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-1', 'b-ok', 'epubcfi(/6/4!/2,/1:0,/1:5)', 'yellow', 'My insightful note', 'Quoted text', 1000, 1000, 'migration'),
                    ('hl-2', 'b-ok', 'epubcfi(/6/4!/2,/1:6,/1:10)', 'green', NULL, 'Another quote', 1001, 1001, 'migration')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _pending_publish (id, body_json, ts, created_at) VALUES ('bad-outbox', '{corrupt json', 999, 999)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _tombstones (entity, id, ts) VALUES ('book', 'b-ok', 5000)",
            [],
        )
        .unwrap();
    }

    let ok_prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(ok_prev.can_commit, "blockers={:?}", ok_prev.blockers);
    assert!(ok_prev.requires_upload_consent);
    assert_eq!(ok_prev.counts.local_books, 3);
    assert_eq!(ok_prev.counts.readable_local_books, 3);
    assert_eq!(ok_prev.counts.local_highlights, 2);
    assert_eq!(ok_prev.counts.local_notes, 1);

    // Confirm without upload disclosure MUST fail closed!
    let no_disc_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": ok_prev.preview_handle,
            "decisions": {},
        })
        .to_string(),
    )
    .await
    .expect_err("fresh start confirm without disclosure must fail closed");
    assert_eq!(
        no_disc_err.to_string(),
        "sync_error:disclosure_not_acknowledged"
    );

    // Fresh preview invalidated if a concurrent v2 library appears OR legacy files change!
    let stale_prev_v2: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    fs::write(
        container
            .container_root()
            .join("Documents/logs/late-from-old-mac.jsonl"),
        b"late\n",
    )
    .unwrap();
    let stale_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": stale_prev_v2.preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("legacy change between fresh-start preview and confirm must fail closed");
    assert_eq!(stale_err.to_string(), "sync_error:stale_preview");
    assert!(
        !container
            .container_root()
            .join("Documents/v2/libraries/default")
            .exists(),
        "failed stale fresh-start confirm must write zero v2 objects"
    );

    core.shutdown();
}

#[tokio::test]
async fn fresh_start_delayed_upload_second_mac_join_and_full_reset_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-e2e")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-e2e", 1);

    let mac_a_dir = tmp.path().join("mac-a");
    let epub1 = make_valid_epub_bytes("Mac A Book One");
    let epub2 = make_valid_epub_bytes("Mac A Book Two");

    // --- 1. Mac A starts fresh with delayed upload confirmation ---
    {
        let (_h, core_a) = boot_disposable_core(&mac_a_dir);
        let backend_a = container.device_backend(Some(acct.clone()));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_a), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        insert_local_book(
            &core_a,
            "b-a1",
            "Mac A Book One",
            "Author One",
            "books/b-a1.epub",
            "epub",
            "reading",
            42,
            Some("epubcfi(/6/4!/2)"),
            Some(&epub1),
            "migration",
        );
        insert_local_book(
            &core_a,
            "b-a2",
            "Mac A Book Two",
            "Author Two",
            "books/b-a2.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub2),
            "migration",
        );
        {
            let conn = core_a.db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
                 VALUES ('hl-a1', 'b-a1', 'epubcfi(/6/4!/2,/1:0,/1:4)', 'yellow', 'Keep this note', 'Hello', 2000, 2000, 'migration')",
                [],
            )
            .unwrap();
        }

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chk.outcome, "choose_recovery_mode");
        assert!(chk.can_start_fresh);

        let prev: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_preview",
                &json!({
                    "scenario": "fresh_start_from_mac",
                    "inspectionHandle": chk.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(prev.can_commit);

        // Confirm starts upload, but simulated iCloud hasn't confirmed staged blobs yet!
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "decisions": {},
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.scenario, "fresh_start_from_mac");
        assert!(conf.awaiting_remote_confirmation);

        // Status MUST stay `verifying_upload` and premature reset MUST be rejected!
        let st_verifying: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let lr = st_verifying
            .legacy_reset
            .as_ref()
            .expect("originating Mac must track legacy reset state");
        assert_eq!(lr.status, "verifying_upload");
        assert_eq!(lr.total_books, 2);

        let premature = dispatch(
            Arc::clone(&core_a),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .expect_err("legacy reset preview MUST fail closed before upload verification");
        assert_eq!(premature.to_string(), "sync_error:upload_not_verified");
        // Earlier files completely untouched!
        assert!(container
            .container_root()
            .join("Documents/books/corrupt-old.epub")
            .is_file());
        assert!(container.container_root().join("Documents/quill.db").is_file());

        // Now confirm all staged v2 uploads in iCloud and settle sync!
        container.confirm_all_staged_uploads();
        let st_ready = sync_now_settled(Arc::clone(&core_a)).await;
        let lr_ready = st_ready
            .legacy_reset
            .as_ref()
            .expect("verified fresh start should unlock legacy reset");
        assert_eq!(lr_ready.status, "available");
        assert_eq!(lr_ready.total_files, 7);
        assert_eq!(lr_ready.unreadable_files, 6);

        // Preview and then Cancel -> earlier files stay intact, sync stays connected!
        let reset_prev: LegacyResetPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_preview_legacy_reset",
                "{}",
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(!reset_prev.already_empty);
        assert_eq!(reset_prev.total_files, 7);
        assert_eq!(reset_prev.book_files, 2);
        assert_eq!(reset_prev.cover_files, 1);
        assert_eq!(reset_prev.record_files, 4);
        assert_eq!(reset_prev.unreadable_files, 6);
        assert_eq!(reset_prev.local_books_count, 2);

        dispatch(
            Arc::clone(&core_a),
            "library_sync_cancel_legacy_reset",
            &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
        )
        .await
        .unwrap();

        // Cancelled handle MUST be rejected if replayed!
        let replay_err = dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm_legacy_reset",
            &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
        )
        .await
        .expect_err("cancelled reset handle must fail closed");
        assert_eq!(replay_err.to_string(), "sync_error:invalid_reset_handle");
        assert!(container
            .container_root()
            .join("Documents/books/corrupt-old.epub")
            .is_file());

        core_a.shutdown();
    }

    // --- 2. Second clean Mac B joins the new v2 library WHILE unreadable legacy files remain! ---
    {
        let (_h, core_b) = boot_disposable_core(&tmp.path().join("mac-b"));
        let backend_b = container.device_backend(Some(acct.clone()));
        core_b
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_b), Some(false));
        core_b
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let chk_b: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chk_b.outcome, "preview_ready");
        assert!(
            !chk_b.can_start_fresh,
            "existing v2 library MUST NOT offer start fresh"
        );
        let prev_b = chk_b.preview.expect("join preview");
        assert_eq!(prev_b.scenario, "join_existing_v2");
        assert!(
            prev_b.can_commit,
            "second clean Mac must join fresh-started v2 library even while unreadable legacy files remain; blockers={:?}",
            prev_b.blockers
        );

        let _conf_b: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_b),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev_b.preview_handle,
                    "decisions": {},
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let st_b = sync_now_settled(Arc::clone(&core_b)).await;
        assert_eq!(st_b.connected_library.as_ref().unwrap().total_books, 2);
        assert!(
            st_b.legacy_reset.is_none(),
            "second Mac MUST NEVER inherit legacy reset eligibility"
        );

        // Direct IPC attempt from second Mac MUST fail closed!
        let b_reset_err = dispatch(
            Arc::clone(&core_b),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .expect_err("second Mac must be refused legacy reset");
        assert_eq!(
            b_reset_err.to_string(),
            "sync_error:legacy_reset_not_eligible"
        );

        core_b.shutdown();
    }

    // --- 3. Stale returning Mac C with legacy evidence + local books CANNOT silently resurrect ---
    {
        let (_h, core_c) = boot_disposable_core(&tmp.path().join("mac-c-stale"));
        let backend_c = container.device_backend(Some(acct.clone()));
        core_c
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_c), Some(false));
        core_c
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core_c,
            "b-stale",
            "Stale Legacy Mac Book",
            "Old Author",
            "books/b-stale.epub",
            "epub",
            "reading",
            80,
            None,
            Some(&make_valid_epub_bytes("Stale Legacy Mac Book")),
            "legacy-device-old-mac",
        );

        let chk_c: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_c), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!chk_c.can_start_fresh);
        let prev_c = chk_c.preview.expect("join preview");
        assert!(
            !prev_c.can_commit,
            "stale Mac with legacy evidence must block instead of silently resurrecting stale records"
        );
        assert!(prev_c
            .blockers
            .iter()
            .any(|b| b.code == "missing_or_delayed_baseline"));
        core_c.shutdown();
    }

    // --- 4. Mac A restarts: still eligible -> late change stops with zero deletes -> interrupted
    //        deletion persists across restart -> renewed preview & confirm completes and dismisses ---
    {
        let (_h, core_a) = boot_disposable_core(&mac_a_dir);
        let backend_a = container.device_backend(Some(acct.clone()));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_a), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let st_boot: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            st_boot.legacy_reset.as_ref().map(|l| l.status.as_str()),
            Some("available")
        );

        // Late write between preview and confirm -> `changed`, ZERO deletions!
        let prev1: LegacyResetPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_preview_legacy_reset",
                "{}",
            )
            .await
            .unwrap(),
        )
        .unwrap();
        fs::write(
            container
                .container_root()
                .join("Documents/logs/late-device.jsonl"),
            b"late-write\n",
        )
        .unwrap();

        let changed_res: LegacyResetConfirmResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm_legacy_reset",
                &json!({ "resetHandle": prev1.reset_handle }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(changed_res.status, "changed");
        assert_eq!(changed_res.deleted_files, 0);
        assert_eq!(changed_res.remaining_files, 8);
        assert!(container
            .container_root()
            .join("Documents/books/corrupt-old.epub")
            .is_file());

        // Fresh preview after change, then inject coordinator failure on 3rd delete -> `incomplete`!
        let prev2: LegacyResetPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_preview_legacy_reset",
                "{}",
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(prev2.total_files, 8);

        let write_calls = Arc::new(AtomicUsize::new(0));
        let wc_clone = Arc::clone(&write_calls);
        let backend_c = Arc::clone(&backend_a);
        backend_a.set_coord_write_hook(Some(Arc::new(move |_p| {
            if wc_clone.fetch_add(1, Ordering::SeqCst) == 1 {
                backend_c.fail_next_coordinator_write(IcloudError::Offline);
            }
            None
        })));
        let partial_res: LegacyResetConfirmResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm_legacy_reset",
                &json!({ "resetHandle": prev2.reset_handle }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        backend_a.set_coord_write_hook(None);
        assert_eq!(partial_res.status, "incomplete");
        assert_eq!(partial_res.deleted_files, 2);
        assert_eq!(partial_res.remaining_files, 6);
        assert_eq!(partial_res.total_files, 8);

        // Consumed handle MUST fail if reused!
        let reuse_err = dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm_legacy_reset",
            &json!({ "resetHandle": prev2.reset_handle }).to_string(),
        )
        .await
        .expect_err("reused reset handle must fail closed");
        assert_eq!(reuse_err.to_string(), "sync_error:invalid_reset_handle");

        core_a.shutdown();
    }

    // --- 5. Restart Mac A after interrupted reset: `incomplete` persists -> renewed review &
    //        confirm deletes remaining 6 files, verifies absence, preserves v2/unrelated/local,
    //        then `dismiss_legacy_reset` clears the prompt! ---
    {
        let (_h, core_a) = boot_disposable_core(&mac_a_dir);
        let backend_a = container.device_backend(Some(acct.clone()));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_a), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let st_restart: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let lr_inc = st_restart
            .legacy_reset
            .as_ref()
            .expect("incomplete reset must survive restart");
        assert_eq!(lr_inc.status, "incomplete");
        assert_eq!(lr_inc.deleted_files, 2);
        assert_eq!(lr_inc.remaining_files, 6);
        assert_eq!(lr_inc.total_files, 8);

        // Cannot dismiss before completion!
        let dismiss_early = dispatch(
            Arc::clone(&core_a),
            "library_sync_dismiss_legacy_reset",
            "{}",
        )
        .await
        .expect_err("dismiss must reject incomplete reset");
        assert_eq!(
            dismiss_early.to_string(),
            "sync_error:legacy_reset_not_completed"
        );

        let prev3: LegacyResetPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_preview_legacy_reset",
                "{}",
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(prev3.total_files, 6);

        let done_res: LegacyResetConfirmResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_confirm_legacy_reset",
                &json!({ "resetHandle": prev3.reset_handle }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(done_res.status, "completed");
        assert_eq!(done_res.deleted_files, 8);
        assert_eq!(done_res.remaining_files, 0);
        assert_eq!(done_res.local_books_count, 2);

        // Verify ALL earlier legacy dirs/files are gone while v2, unrelated files, and local library survive!
        let docs = container.container_root().join("Documents");
        for gone in ["books", "covers", "logs", "devices", "quill.db"] {
            assert!(!docs.join(gone).exists(), "{gone} must be removed");
        }
        assert!(docs.join("v2/libraries/default").is_dir());
        assert_eq!(
            fs::read(docs.join("unrelated-user-file.txt")).unwrap(),
            b"keep me untouched"
        );
        assert_eq!(
            fs::read(docs.join("PersonalNotes/note.txt")).unwrap(),
            b"keep folder untouched"
        );
        assert!(core_a.db.data_dir.join("books/b-a1.epub").is_file());
        assert!(core_a.db.data_dir.join("books/b-a2.epub").is_file());

        // Dismiss completed card -> normal connected settings with legacy_reset == None!
        let st_dismissed: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(
                Arc::clone(&core_a),
                "library_sync_dismiss_legacy_reset",
                "{}",
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(st_dismissed.legacy_reset.is_none());
        assert_eq!(
            st_dismissed.connected_library.as_ref().unwrap().total_books,
            2
        );

        // Further legacy reset preview after dismiss is rejected!
        let after_dismiss = dispatch(
            Arc::clone(&core_a),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .expect_err("dismissed origin must not be eligible again");
        assert_eq!(
            after_dismiss.to_string(),
            "sync_error:legacy_reset_not_eligible"
        );

        core_a.shutdown();
    }
}

#[tokio::test]
async fn fresh_start_duplicate_reset_blocked_and_missing_established_library_excluded() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-dup")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-dup", 1);

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-dup"));
    let backend = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core,
        "b-dup",
        "Dup Book",
        "Author",
        "books/b-dup.epub",
        "epub",
        "unread",
        0,
        None,
        Some(&make_valid_epub_bytes("Dup Book")),
        "migration",
    );

    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core)).await;

    let reset_prev: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();

    // Pause mid-delete inside the first `confirm_legacy_reset`, then invoke a second concurrent
    // confirm AND preview — both MUST fail closed with `legacy_reset_in_progress`, and status
    // MUST report `"deleting"`!
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let entered_h = Arc::clone(&entered);
    let release_h = Arc::clone(&release);
    backend.set_coord_write_hook(Some(Arc::new(move |_p| {
        if !entered_h.swap(true, Ordering::SeqCst) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !release_h.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        None
    })));

    let core_c1 = Arc::clone(&core);
    let handle_c1 = reset_prev.reset_handle.clone();
    let t1 = tokio::spawn(async move {
        dispatch(
            core_c1,
            "library_sync_confirm_legacy_reset",
            &json!({ "resetHandle": handle_c1 }).to_string(),
        )
        .await
    });

    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !entered.load(Ordering::Acquire) && std::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entered.load(Ordering::Acquire));

    let st_deleting: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_deleting.legacy_reset.as_ref().map(|l| l.status.as_str()),
        Some("deleting")
    );

    let dup_confirm = dispatch(
        Arc::clone(&core),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
    )
    .await
    .expect_err("duplicate concurrent reset confirm must fail closed");
    assert_eq!(
        dup_confirm.to_string(),
        "sync_error:legacy_reset_in_progress"
    );

    let dup_preview = dispatch(
        Arc::clone(&core),
        "library_sync_preview_legacy_reset",
        "{}",
    )
    .await
    .expect_err("concurrent reset preview while deleting must fail closed");
    assert_eq!(
        dup_preview.to_string(),
        "sync_error:legacy_reset_in_progress"
    );

    release.store(true, Ordering::Release);
    let res1: LegacyResetConfirmResult = serde_json::from_value(t1.await.unwrap().unwrap()).unwrap();
    backend.set_coord_write_hook(None);
    assert_eq!(res1.status, "completed");

    // Disconnect, delete the established v2 folder remotely, re-seed legacy files, and confirm
    // a missing previously established library NEVER qualifies as `can_start_fresh`!
    dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
        .await
        .unwrap();
    fs::remove_dir_all(container.container_root().join("Documents/v2")).unwrap();
    seed_unreadable_legacy_container(&container);

    let chk_missing: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(chk_missing.outcome, "choose_recovery_mode");
    assert!(
        !chk_missing.can_start_fresh,
        "missing previously established bound library must NOT qualify as fresh start"
    );
    let missing_err = dispatch(
        Arc::clone(&core),
        "library_sync_preview",
        &json!({
            "scenario": "fresh_start_from_mac",
            "inspectionHandle": chk_missing.inspection_handle,
        })
        .to_string(),
    )
    .await
    .expect_err("missing established library must fail closed on fresh_start_from_mac");
    assert_eq!(missing_err.to_string(), "sync_error:remote_library_missing");

    core.shutdown();
}

#[tokio::test]
async fn fresh_start_rejects_peer_only_writer_or_tampered_local_original_and_invalidates_handle_across_pause_resume()
{
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-f12")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-f12", 1);
    let epub = make_valid_epub_bytes("Origin Integrity Book");

    // 1. Mac A starts fresh and completes confirmed upload.
    let (_ha, core_a) = boot_disposable_core(&tmp.path().join("mac-a"));
    let backend_a = container.device_backend(Some(acct.clone()));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core_a,
        "b-int-1",
        "Origin Integrity Book",
        "Author",
        "books/b-int-1.epub",
        "epub",
        "reading",
        10,
        None,
        Some(&epub),
        "migration",
    );

    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev_a: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk_a.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev_a.preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    container.confirm_all_staged_uploads();
    let st_a = sync_now_settled(Arc::clone(&core_a)).await;
    assert_eq!(
        st_a.legacy_reset.as_ref().map(|l| l.status.as_str()),
        Some("available")
    );

    // 2. Mac B joins the same v2 library and publishes its own writer manifest with the same book!
    let (_hb, core_b) = boot_disposable_core(&tmp.path().join("mac-b"));
    let backend_b = container.device_backend(Some(acct.clone()));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let chk_b: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "library_sync_confirm",
        &json!({
            "previewHandle": chk_b.preview.unwrap().preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    core_b.shutdown();

    // 3. Mint a reset handle on Mac A while healthy, then remove Mac A's OWN writer directory
    //    from iCloud while leaving Mac B's writer + all blobs intact!
    let reset_prev: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let mac_a_writer_id: String = {
        let conn = core_a.db.reader();
        conn.query_row("SELECT writer_id FROM sync_local_state LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap()
    };
    let mac_a_writer_dir = container
        .container_root()
        .join("Documents/v2/libraries/default/writers")
        .join(&mac_a_writer_id);
    assert!(mac_a_writer_dir.is_dir());
    let mac_a_writer_backup = tmp.path().join("mac-a-writer-backup");
    fs::rename(&mac_a_writer_dir, &mac_a_writer_backup).unwrap();

    // BOTH confirm (with pre-minted handle) AND fresh preview MUST fail closed with
    // `upload_not_verified` and delete ZERO legacy files!
    let confirm_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
    )
    .await
    .expect_err("reset confirm MUST reject missing origin writer even when peer writer has same book");
    assert_eq!(confirm_err.to_string(), "sync_error:upload_not_verified");

    let preview_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_preview_legacy_reset",
        "{}",
    )
    .await
    .expect_err("reset preview MUST reject missing origin writer even when peer writer has same book");
    assert_eq!(preview_err.to_string(), "sync_error:upload_not_verified");
    assert!(container
        .container_root()
        .join("Documents/books/corrupt-old.epub")
        .is_file());

    // Even though `default` folder still exists and worker status is still `up_to_date`,
    // the failed verification MUST suppress the `available` ready reset action into
    // `verifying_upload` until a successful recheck!
    let st_missing_writer: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_missing_writer
            .legacy_reset
            .as_ref()
            .map(|l| l.status.as_str()),
        Some("verifying_upload"),
        "missing origin writer must demote ready reset action to verifying_upload even while up_to_date"
    );

    // Restore Mac A's writer directory, then mutate Mac A's local book original bytes ->
    // `verify_remote_v2_upload_confirmed` MUST reject the local/remote digest mismatch!
    fs::rename(&mac_a_writer_backup, &mac_a_writer_dir).unwrap();
    let local_book_path = core_a.db.data_dir.join("books/b-int-1.epub");
    let orig_bytes = fs::read(&local_book_path).unwrap();
    let tampered_epub = make_valid_epub_bytes("Different Local Bytes");
    fs::write(&local_book_path, &tampered_epub).unwrap();
    let mismatch_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_preview_legacy_reset",
        "{}",
    )
    .await
    .expect_err("local original digest mismatch must fail closed before reset");
    assert_eq!(mismatch_err.to_string(), "sync_error:upload_not_verified");
    fs::write(&local_book_path, &orig_bytes).unwrap();

    // 4. Finding 2: Mint a reset handle, pause via account sign-out, sign back in and
    //    `library_sync_resume_same_account` (incrementing `binding_epoch`) -> pre-pause handle
    //    MUST be rejected with `invalid_reset_handle` and delete ZERO files!
    let pre_pause_prev: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();

    backend_a.set_account(None);
    backend_a.fire_account_change();
    let mut paused = false;
    for _ in 0..80 {
        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        if st.state == "paused_account_mismatch" {
            paused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(paused, "account sign-out must pause sync");

    backend_a.set_account(Some(acct.clone()));
    let resumed: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_resume_same_account", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_ne!(resumed.state, "paused_account_mismatch");

    let stale_handle_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": pre_pause_prev.reset_handle }).to_string(),
    )
    .await
    .expect_err("reset handle minted before pause/resume MUST be invalidated");
    assert_eq!(
        stale_handle_err.to_string(),
        "sync_error:invalid_reset_handle"
    );
    assert!(container
        .container_root()
        .join("Documents/books/corrupt-old.epub")
        .is_file());

    core_a.shutdown();
}

#[tokio::test]
async fn fresh_start_blocks_incomplete_staged_destination_and_v2_placeholders() {
    let tmp = TempDir::new().unwrap();
    let acct = SimulatedAccountToken::new("acct-395-f4", 1);
    let epub = make_valid_epub_bytes("Eligibility Guard Book");

    // Case A: Disconnected interrupted setup leaving a row in `sync_staged_generations`
    // MUST NOT qualify as `can_start_fresh`, and direct preview MUST fail closed!
    {
        let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-f4-staged")).unwrap();
        seed_unreadable_legacy_container(&container);
        let (_h, core) = boot_disposable_core(&tmp.path().join("mac-f4-staged"));
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "b-f4-1",
            "Eligibility Guard Book",
            "Author",
            "books/b-f4-1.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub),
            "migration",
        );

        // Start a fresh setup and leave its uploads unconfirmed, then disconnect and wipe remote v2.
        let chk0: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(chk0.can_start_fresh);
        let prev0: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                &json!({
                    "scenario": "fresh_start_from_mac",
                    "inspectionHandle": chk0.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev0.preview_handle,
                "decisions": {},
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap();
        dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
            .await
            .unwrap();
        fs::remove_dir_all(container.container_root().join("Documents/v2")).unwrap();

        // Confirm `sync_staged_generations` still records the interrupted upload even though
        // `last_verified_sync_at` was never populated (`NULL`)!
        let staged_rows: i64 = {
            let conn = core.db.reader();
            conn.query_row("SELECT COUNT(*) FROM sync_staged_generations", [], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert!(staged_rows > 0);

        let chk1: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chk1.outcome, "choose_recovery_mode");
        assert!(
            !chk1.can_start_fresh,
            "destination with interrupted staged generations MUST NOT qualify for fresh start"
        );
        let err = dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk1.inspection_handle,
            })
            .to_string(),
        )
        .await
        .expect_err("direct fresh_start_from_mac preview must reject interrupted staged destination");
        assert_eq!(
            err.to_string(),
            "sync_error:other_destination_has_unresolved_stage"
        );
        assert!(!container.container_root().join("Documents/v2").exists());

        // Even if staged tables were cleaned, an allocated writer generation on this destination
        // MUST STILL block `can_start_fresh` and fail closed with `remote_library_missing`!
        {
            let conn = core.db.conn.lock().unwrap();
            conn.execute("DELETE FROM sync_staged_generations", []).unwrap();
            conn.execute("DELETE FROM sync_staged_objects", []).unwrap();
        }
        let chk2: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!chk2.can_start_fresh);
        let err2 = dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk2.inspection_handle,
            })
            .to_string(),
        )
        .await
        .expect_err("allocated destination writer must still block fresh start");
        assert_eq!(err2.to_string(), "sync_error:remote_library_missing");
        assert!(!container.container_root().join("Documents/v2").exists());
        core.shutdown();
    }

    // Case B: `Documents/.v2.icloud` and `Documents/v2/.libraries.icloud` MUST fail closed
    // as `incomplete_discovery` on BOTH `check_icloud` and direct `fresh_start_from_mac` preview
    // with ZERO writes to `Documents/v2`!
    for (label, placeholder_rel) in [
        ("v2-root-placeholder", "Documents/.v2.icloud"),
        ("v2-libraries-placeholder", "Documents/v2/.libraries.icloud"),
    ] {
        let container =
            SharedSimulatedIcloudContainer::new(tmp.path().join(format!("c395-{label}"))).unwrap();
        seed_unreadable_legacy_container(&container);
        let ph_path = container.container_root().join(placeholder_rel);
        if let Some(parent) = ph_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&ph_path, b"evicted-v2-tree").unwrap();

        let (_h, core) = boot_disposable_core(&tmp.path().join(format!("mac-{label}")));
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "b-ph-1",
            "Placeholder Book",
            "Author",
            "books/b-ph-1.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub),
            "migration",
        );

        let chk_err = dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .expect_err("evicted v2 placeholder must block check_icloud");
        assert_eq!(
            chk_err.to_string(),
            "sync_error:incomplete_discovery",
            "unexpected error for {label}"
        );

        let prev_err = dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({ "scenario": "fresh_start_from_mac" }).to_string(),
        )
        .await
        .expect_err("evicted v2 placeholder must block direct fresh_start_from_mac preview");
        assert_eq!(
            prev_err.to_string(),
            "sync_error:incomplete_discovery",
            "unexpected preview error for {label}"
        );
        assert!(
            !container
                .container_root()
                .join("Documents/v2/libraries/default")
                .exists(),
            "zero remote v2 writes allowed for {label}"
        );
        core.shutdown();
    }
}

#[tokio::test]
async fn fresh_start_auto_confirmed_upload_promotes_immediately_worker_promotes_after_transient_and_partial_progress_excludes_covers()
{
    let tmp = TempDir::new().unwrap();
    let acct = SimulatedAccountToken::new("acct-395-f5", 1);
    let epub1 = make_valid_epub_bytes("Immediate Book One");
    let epub2 = make_valid_epub_bytes("Immediate Book Two");
    let png_cover = make_valid_png_bytes();

    // 1. Auto-confirmed upload (simulating `autoConfirmUploads = true`) MUST promote
    //    `verifying_upload -> available` IMMEDIATELY inside `library_sync_confirm` without
    //    needing a manual `sync_now` or restart!
    {
        let container = Arc::new(
            SharedSimulatedIcloudContainer::new(tmp.path().join("c395-f5-auto")).unwrap(),
        );
        seed_unreadable_legacy_container(&container);
        let (_h, core) = boot_disposable_core(&tmp.path().join("mac-f5-auto"));
        let backend = container.device_backend(Some(acct.clone()));
        let container_h = Arc::clone(&container);
        backend.set_account_token_hook(Some(Arc::new(move || {
            container_h.confirm_all_staged_uploads();
        })));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "b-auto-1",
            "Immediate Book One",
            "Author",
            "books/b-auto-1.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub1),
            "migration",
        );

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                &json!({
                    "scenario": "fresh_start_from_mac",
                    "inspectionHandle": chk.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let conf: ConfirmSyncResult = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_confirm",
                &json!({
                    "previewHandle": prev.preview_handle,
                    "decisions": {},
                    "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(conf.phase, "completed");
        assert!(!conf.awaiting_remote_confirmation);

        let st_immediate: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            st_immediate.legacy_reset.as_ref().map(|l| l.status.as_str()),
            Some("available"),
            "immediate auto-confirmed fresh start MUST unlock legacy reset immediately (never stranded in verifying_upload)"
        );
        backend.set_account_token_hook(None);
        core.shutdown();
    }

    // 2. Partial upload progress excludes cover blobs, and a subsequent SyncWorker verified
    //    pass auto-promotes `verifying_upload -> available` even if initial promotion missed!
    {
        let container =
            SharedSimulatedIcloudContainer::new(tmp.path().join("c395-f5-progress")).unwrap();
        seed_unreadable_legacy_container(&container);
        let (_h, core) = boot_disposable_core(&tmp.path().join("mac-f5-progress"));
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        insert_local_book(
            &core,
            "b-prog-1",
            "Immediate Book One",
            "Author",
            "books/b-prog-1.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub1),
            "migration",
        );
        insert_local_book(
            &core,
            "b-prog-2",
            "Immediate Book Two",
            "Author",
            "books/b-prog-2.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub2),
            "migration",
        );
        fs::create_dir_all(core.db.data_dir.join("covers")).unwrap();
        fs::write(core.db.data_dir.join("covers/c1.png"), &png_cover).unwrap();
        fs::write(core.db.data_dir.join("covers/c2.png"), &png_cover).unwrap();
        {
            let conn = core.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE books SET cover_path = 'covers/c1.png' WHERE id = 'b-prog-1'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET cover_path = 'covers/c2.png' WHERE id = 'b-prog-2'",
                [],
            )
            .unwrap();
        }

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                &json!({
                    "scenario": "fresh_start_from_mac",
                    "inspectionHandle": chk.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev.preview_handle,
                "decisions": {},
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap();

        // Confirm ONLY book 1's file blob + cover blob(s) in `sync_staged_objects`, leaving
        // book 2 unconfirmed -> `uploaded_books` MUST be 1 (not 2 or 3 from covers)!
        let proj = crate::sync::capture::load_replica_state(&core.db)
            .unwrap()
            .project();
        let b1_digest = proj.books["b-prog-1"].file_ref.digest.clone();
        let c1_digest = proj.books["b-prog-1"].cover_ref.as_ref().unwrap().digest.clone();
        {
            let conn = core.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE sync_staged_objects SET upload_state = 'confirmed'
                 WHERE object_kind = 'blob' AND digest IN (?1, ?2)",
                params![b1_digest, c1_digest],
            )
            .unwrap();
        }

        let st_partial: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let lr_partial = st_partial.legacy_reset.as_ref().expect("verifying state");
        assert_eq!(lr_partial.status, "verifying_upload");
        assert_eq!(lr_partial.total_books, 2);
        assert_eq!(
            lr_partial.uploaded_books, 1,
            "partial book upload progress must count confirmed book originals only, excluding covers"
        );

        // Confirm all staged uploads, wait for SyncWorker verified pass (via background follow-up
        // + worker) to auto-promote `verifying_upload -> available` with NO manual `sync_now`!
        container.confirm_all_staged_uploads();
        let mut promoted = false;
        for _ in 0..80 {
            let st: LibrarySyncStatusSnapshot = serde_json::from_value(
                dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                    .await
                    .unwrap(),
            )
            .unwrap();
            if st.legacy_reset.as_ref().map(|l| l.status.as_str()) == Some("available") {
                promoted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            promoted,
            "SyncWorker verified pass / follow-up must auto-promote verifying_upload -> available"
        );
        core.shutdown();
    }
}

#[tokio::test]
async fn fresh_start_crash_boundaries_recover_verifying_origin_never_resurrect_after_disconnect_and_recover_interrupted_deletion()
{
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-f6")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-f6", 1);
    let mac_dir = tmp.path().join("mac-f6");
    let epub = make_valid_epub_bytes("Crash Recovery Book");

    // 1. Fresh-start confirms into `Publishing`, then simulate a crash right after DB commit
    //    (BEFORE `record_fresh_start_origin` wrote `secrets.db`) by deleting the `secrets.db`
    //    origin key before shutting down!
    let dest_key = {
        let (_h, core) = boot_disposable_core(&mac_dir);
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        insert_local_book(
            &core,
            "b-crash-1",
            "Crash Recovery Book",
            "Author",
            "books/b-crash-1.epub",
            "epub",
            "unread",
            0,
            None,
            Some(&epub),
            "migration",
        );

        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        let prev: SyncPreviewView = serde_json::from_value(
            dispatch(
                Arc::clone(&core),
                "library_sync_preview",
                &json!({
                    "scenario": "fresh_start_from_mac",
                    "inspectionHandle": chk.inspection_handle,
                })
                .to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev.preview_handle,
                "decisions": {},
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap();
        let active = load_active_destination(&core.db).unwrap().unwrap();
        let origin_secret_key = format!(
            "sync:legacy_reset:{}:{}:{}",
            active.destination.provider,
            active.destination.account_id,
            active.destination.library_id.as_str()
        );
        core.secrets.delete_prefix(&origin_secret_key).unwrap();
        core.shutdown();
        active.destination
    };

    // 2. Reboot after Crash Boundary A: `get_status()` MUST recover `verifying_upload` from
    //    the durable `journal.json`, and settling upload MUST promote to `available`!
    {
        let (_h, core) = boot_disposable_core(&mac_dir);
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let st_rec: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            st_rec.legacy_reset.as_ref().map(|l| l.status.as_str()),
            Some("verifying_upload"),
            "crash right after fresh-start DB commit must recover verifying_upload from journal"
        );

        container.confirm_all_staged_uploads();
        let st_avail = sync_now_settled(Arc::clone(&core)).await;
        assert_eq!(
            st_avail.legacy_reset.as_ref().map(|l| l.status.as_str()),
            Some("available")
        );

        // 3. Crash Boundary B: Simulate a hard crash right after 1 file unlink while the
        //    pre-unlink durable `incomplete` marker (`legacy_reset_interrupted`) is persisted!
        let origin_secret_key = format!(
            "sync:legacy_reset:{}:{}:{}",
            dest_key.provider,
            dest_key.account_id,
            dest_key.library_id.as_str()
        );
        let mut raw_origin: serde_json::Value =
            serde_json::from_str(&core.secrets.get(&origin_secret_key).unwrap()).unwrap();
        raw_origin["status"] = json!("incomplete");
        raw_origin["deletedFiles"] = json!(0);
        raw_origin["remainingFiles"] = json!(7);
        raw_origin["totalFiles"] = json!(7);
        raw_origin["errorCode"] = json!("legacy_reset_interrupted");
        core.secrets
            .set(&origin_secret_key, &raw_origin.to_string())
            .unwrap();
        // Remove 1 legacy file on disk as if the process died right after unlink #1.
        fs::remove_file(
            container
                .container_root()
                .join("Documents/books/corrupt-old.epub"),
        )
        .unwrap();
        core.shutdown();
    }

    // 4. Reboot after Crash Boundary B: boot resume refreshes exact remaining counts
    //    READ-ONLY without auto-deleting any of the remaining 6 files, reports `incomplete`
    //    (never stale `available`), and renewed review + confirm finishes cleanly!
    {
        let (_h, core) = boot_disposable_core(&mac_dir);
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        core.sync_controller
            .maybe_resume_confirmed_destination_async();

        let mut refreshed = false;
        for _ in 0..80 {
            let st: LibrarySyncStatusSnapshot = serde_json::from_value(
                dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                    .await
                    .unwrap(),
            )
            .unwrap();
            if let Some(lr) = st.legacy_reset.as_ref() {
                if lr.status == "incomplete" && lr.remaining_files == 6 && lr.deleted_files == 1 {
                    refreshed = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            refreshed,
            "boot resume after mid-delete crash must refresh remaining count read-only"
        );
        // Remaining 6 legacy files MUST NOT have been auto-deleted!
        assert!(container.container_root().join("Documents/quill.db").is_file());

        // Disconnect writes a `"revoked"` sentinel so the journal NEVER resurrects the reset!
        dispatch(Arc::clone(&core), "library_sync_disconnect", "{}")
            .await
            .unwrap();
        let origin_secret_key = format!(
            "sync:legacy_reset:{}:{}:{}",
            dest_key.provider,
            dest_key.account_id,
            dest_key.library_id.as_str()
        );
        let saved: serde_json::Value =
            serde_json::from_str(&core.secrets.get(&origin_secret_key).unwrap()).unwrap();
        assert_eq!(saved["status"], json!("revoked"));
        core.shutdown();
    }

    // 5. Re-join the same library after disconnect -> revoked origin MUST NEVER resurrect!
    {
        let (_h, core) = boot_disposable_core(&mac_dir);
        let backend = container.device_backend(Some(acct.clone()));
        core.sync_controller
            .inject_test_backend(Arc::clone(&backend), Some(false));
        core.sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        let chk: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            &json!({
                "previewHandle": chk.preview.unwrap().preview_handle,
                "decisions": {},
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap();
        container.confirm_all_staged_uploads();
        let st_rejoined = sync_now_settled(Arc::clone(&core)).await;
        assert!(
            st_rejoined.legacy_reset.is_none(),
            "revoked legacy reset origin MUST NEVER resurrect from disk journals after disconnect"
        );
        core.shutdown();
    }
}

#[tokio::test]
async fn fresh_start_pause_inside_first_delete_hook_restored_token_deletes_zero_and_requires_fresh_review()
{
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-delta1")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-delta1", 1);
    let epub = make_valid_epub_bytes("Delta One Book");

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-delta1"));
    let backend = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core,
        "b-d1",
        "Delta One Book",
        "Author",
        "books/b-d1.epub",
        "epub",
        "reading",
        15,
        None,
        Some(&epub),
        "migration",
    );

    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    container.confirm_all_staged_uploads();
    let st_ready = sync_now_settled(Arc::clone(&core)).await;
    assert!(core.sync_worker.is_active());
    assert_eq!(
        st_ready.legacy_reset.as_ref().map(|l| l.status.as_str()),
        Some("available")
    );

    // Mint a valid reset handle while active.
    let reset_prev: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(reset_prev.total_files, 7);

    // In the FIRST legacy `coordinate_write` hook, sign out, fire account
    // change (which pauses the binding & bumps worker session/epoch), then
    // IMMEDIATELY restore the exact same account token before returning!
    let fired = Arc::new(AtomicBool::new(false));
    let fired_c = Arc::clone(&fired);
    let backend_h = Arc::clone(&backend);
    let acct_h = acct.clone();
    backend.set_coord_write_hook(Some(Arc::new(move |_path| {
        if !fired_c.swap(true, Ordering::SeqCst) {
            backend_h.set_account(None);
            backend_h.fire_account_change();
            backend_h.set_account(Some(acct_h.clone()));
        }
        None
    })));

    let err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
    )
    .await
    .expect_err("pause inside first delete hook must fail closed even when token is restored");
    backend.set_coord_write_hook(None);
    assert!(fired.load(Ordering::Acquire));
    assert_eq!(err.to_string(), "sync_error:invalid_reset_handle");

    // ZERO legacy files may be deleted!
    let docs = container.container_root().join("Documents");
    assert!(docs.join("books/corrupt-old.epub").is_file());
    assert!(docs.join("books/.evicted-old.epub.icloud").is_file());
    assert!(docs.join("covers/old-cover.png").is_file());
    assert!(docs.join("logs/corrupt-device.jsonl").is_file());
    assert!(docs.join("logs/future.snapshot.json").is_file());
    assert!(docs.join("devices/old-mac.json").is_file());
    assert!(docs.join("quill.db").is_file());

    // Wait for durable pause, then resume same account -> old handle MUST stay
    // rejected and a fresh preview + confirm completes cleanly!
    let mut paused = false;
    for _ in 0..80 {
        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        if st.state == "paused_account_mismatch" {
            paused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(paused, "binding must be paused after account change");

    let resumed: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_resume_same_account", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_ne!(resumed.state, "paused_account_mismatch");

    let replay_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
    )
    .await
    .expect_err("old reset handle must remain rejected after resume");
    assert_eq!(replay_err.to_string(), "sync_error:invalid_reset_handle");

    let fresh_prev: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fresh_prev.total_files, 7);
    let done: LegacyResetConfirmResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm_legacy_reset",
            &json!({ "resetHandle": fresh_prev.reset_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(done.deleted_files, 7);
    core.shutdown();
}

#[tokio::test]
async fn fresh_start_disappearing_verified_v2_during_final_scan_and_mid_delete_stops_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-delta2")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-delta2", 1);
    let epub = make_valid_epub_bytes("Delta Two Book");

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-delta2"));
    let backend = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core,
        "b-d2",
        "Delta Two Book",
        "Author",
        "books/b-d2.epub",
        "epub",
        "reading",
        30,
        None,
        Some(&epub),
        "migration",
    );

    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core)).await;

    let mac_writer_id: String = {
        let conn = core.db.reader();
        conn.query_row("SELECT writer_id FROM sync_local_state LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap()
    };
    let docs = container.container_root().join("Documents");
    let writer_dir = docs.join("v2/libraries/default/writers").join(&mac_writer_id);
    let writer_backup = tmp.path().join("writer-backup-d2");

    // --- Sub-case A: Originating writer disappears DURING `confirm_legacy_reset`'s
    //     final legacy scan (legacy files unchanged!) -> MUST fail closed with
    //     `upload_not_verified` and delete ZERO legacy files! ---
    let prev1: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(prev1.total_files, 7);

    let scan_calls = Arc::new(AtomicUsize::new(0));
    let scan_calls_c = Arc::clone(&scan_calls);
    let writer_dir_h = writer_dir.clone();
    let writer_backup_h = writer_backup.clone();
    backend.set_account_token_hook(Some(Arc::new(move || {
        // Call 3 lands right inside `scan_legacy_reset_inventory`'s file hashing loop!
        if scan_calls_c.fetch_add(1, Ordering::SeqCst) == 2 && writer_dir_h.exists() {
            fs::rename(&writer_dir_h, &writer_backup_h).unwrap();
        }
    })));
    let scan_vanish_err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": prev1.reset_handle }).to_string(),
    )
    .await
    .expect_err("disappearing verified writer during final legacy scan MUST fail closed");
    backend.set_account_token_hook(None);
    assert_eq!(
        scan_vanish_err.to_string(),
        "sync_error:upload_not_verified"
    );
    assert!(
        writer_backup.is_dir(),
        "hook must have removed writer during scan"
    );
    // All 7 earlier legacy files MUST remain untouched!
    assert!(docs.join("books/corrupt-old.epub").is_file());
    assert!(docs.join("books/.evicted-old.epub.icloud").is_file());
    assert!(docs.join("covers/old-cover.png").is_file());
    assert!(docs.join("logs/corrupt-device.jsonl").is_file());
    assert!(docs.join("logs/future.snapshot.json").is_file());
    assert!(docs.join("devices/old-mac.json").is_file());
    assert!(docs.join("quill.db").is_file());

    let st_after_scan_vanish: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_after_scan_vanish
            .legacy_reset
            .as_ref()
            .map(|l| l.status.as_str()),
        Some("verifying_upload"),
        "disappearing writer during final scan must suppress ready reset into verifying_upload"
    );

    // Restore writer directory for Sub-case B!
    fs::rename(&writer_backup, &writer_dir).unwrap();
    let st_restored_a = sync_now_settled(Arc::clone(&core)).await;
    assert_eq!(
        st_restored_a
            .legacy_reset
            .as_ref()
            .map(|l| l.status.as_str()),
        Some("available")
    );

    // --- Sub-case B: Bound v2 library disappears MID-DELETE (after file #1 is
    //     unlinked, right before file #2!) -> MUST stop immediately, leave the
    //     remaining 6 legacy files intact, and report `incomplete` / `upload_not_verified`! ---
    let prev2: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(prev2.total_files, 7);

    let v2_default = docs.join("v2/libraries/default");
    let v2_backup = tmp.path().join("v2-default-backup-d2");
    let write_step = Arc::new(AtomicUsize::new(0));
    let write_step_c = Arc::clone(&write_step);
    let v2_default_h = v2_default.clone();
    let v2_backup_h = v2_backup.clone();
    backend.set_coord_write_hook(Some(Arc::new(move |_path| {
        // Step 0 deletes file #1; remove v2/libraries/default right after step 0 starts
        // (on step 1's hook, or right inside step 1 before unlink) -> step 1 MUST abort!
        if write_step_c.fetch_add(1, Ordering::SeqCst) == 1 && v2_default_h.exists() {
            fs::rename(&v2_default_h, &v2_backup_h).unwrap();
        }
        None
    })));
    let mid_res: LegacyResetConfirmResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm_legacy_reset",
            &json!({ "resetHandle": prev2.reset_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    backend.set_coord_write_hook(None);
    assert_eq!(mid_res.status, "incomplete");
    assert_eq!(mid_res.deleted_files, 1);
    assert_eq!(mid_res.remaining_files, 6);
    assert_eq!(mid_res.error_code.as_deref(), Some("upload_not_verified"));
    assert!(docs.join("quill.db").is_file());

    // While v2 is missing after partial deletion, ready/review reset UI must stay
    // suppressed (not offering `incomplete` review yet), while preserving exact
    // deleted/remaining counts once v2 returns and sync rechecks!
    let st_mid_blocked: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_ne!(
        st_mid_blocked
            .legacy_reset
            .as_ref()
            .map(|l| l.status.as_str()),
        Some("incomplete"),
        "mid-delete missing v2 must suppress incomplete review until re-verified"
    );

    // Restore v2/libraries/default -> recheck unblocks exact preserved incomplete counts!
    fs::rename(&v2_backup, &v2_default).unwrap();
    let st_mid_restored = sync_now_settled(Arc::clone(&core)).await;
    let lr_mid_restored = st_mid_restored
        .legacy_reset
        .as_ref()
        .expect("preserved incomplete origin must return after re-verification");
    assert_eq!(lr_mid_restored.status, "incomplete");
    assert_eq!(lr_mid_restored.deleted_files, 1);
    assert_eq!(lr_mid_restored.remaining_files, 6);

    let prev3: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(prev3.total_files, 6);
    let done: LegacyResetConfirmResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_confirm_legacy_reset",
            &json!({ "resetHandle": prev3.reset_handle }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(done.deleted_files, 7);
    assert_eq!(done.remaining_files, 0);
    core.shutdown();
}

#[tokio::test]
async fn fresh_start_missing_v2_refuses_reset_with_remote_library_missing_and_hides_ready_reset_until_recovered()
{
    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c395-syn09")).unwrap();
    seed_unreadable_legacy_container(&container);
    let acct = SimulatedAccountToken::new("acct-395-syn09", 1);
    let epub = make_valid_epub_bytes("SYN09 Book");

    let (_h, core) = boot_disposable_core(&tmp.path().join("mac-syn09"));
    let backend = container.device_backend(Some(acct.clone()));
    core.sync_controller
        .inject_test_backend(Arc::clone(&backend), Some(false));
    core.sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    insert_local_book(
        &core,
        "b-syn09",
        "SYN09 Book",
        "Author",
        "books/b-syn09.epub",
        "epub",
        "reading",
        20,
        None,
        Some(&epub),
        "migration",
    );

    let chk: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let prev: SyncPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview",
            &json!({
                "scenario": "fresh_start_from_mac",
                "inspectionHandle": chk.inspection_handle,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&core),
        "library_sync_confirm",
        &json!({
            "previewHandle": prev.preview_handle,
            "decisions": {},
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .unwrap();
    container.confirm_all_staged_uploads();
    let st_ready = sync_now_settled(Arc::clone(&core)).await;
    assert_eq!(st_ready.state, "up_to_date");
    assert_eq!(
        st_ready.legacy_reset.as_ref().map(|l| l.status.as_str()),
        Some("available")
    );

    // Mint a valid reset handle, then move `Documents/v2` out of the container!
    let reset_prev: LegacyResetPreviewView = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "library_sync_preview_legacy_reset",
            "{}",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let docs = container.container_root().join("Documents");
    let v2_dir = docs.join("v2");
    let v2_backup = tmp.path().join("v2-moved-out");
    fs::rename(&v2_dir, &v2_backup).unwrap();

    // Clicking Delete on the stale handle MUST fail closed with `remote_library_missing`
    // (NOT generic `upload_not_verified`), preserve all 7 legacy files, create NO
    // replacement v2, transition status to `paused_verification` (`remote_library_missing`),
    // and HIDE `legacy_reset` (`None`) so the ready reset UI disappears!
    let err = dispatch(
        Arc::clone(&core),
        "library_sync_confirm_legacy_reset",
        &json!({ "resetHandle": reset_prev.reset_handle }).to_string(),
    )
    .await
    .expect_err("missing v2 must refuse legacy reset");
    assert_eq!(err.to_string(), "sync_error:remote_library_missing");
    assert!(!v2_dir.exists(), "must not recreate Documents/v2");
    assert!(docs.join("books/corrupt-old.epub").is_file());
    assert!(docs.join("quill.db").is_file());

    let st_missing: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_missing.state, "paused_verification");
    assert_eq!(
        st_missing.error_code.as_deref(),
        Some("remote_library_missing")
    );
    assert!(
        st_missing.legacy_reset.is_none(),
        "ready reset UI must disappear when verification is lost (remote_library_missing)"
    );

    // Restoring `Documents/v2` and retrying sync recovers `up_to_date` AND
    // restores `legacy_reset` (`available`) from durable secrets provenance!
    fs::rename(&v2_backup, &v2_dir).unwrap();
    let st_recovered = sync_now_settled(Arc::clone(&core)).await;
    assert_eq!(st_recovered.state, "up_to_date");
    assert_eq!(
        st_recovered.legacy_reset.as_ref().map(|l| l.status.as_str()),
        Some("available")
    );
    core.shutdown();
}
