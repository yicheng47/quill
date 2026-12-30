//! Two-library real-SQLite tests for #370 M5c:
//! - Open reading session causal basis across arriving remote edits
//! - Reading position conflicts (including equal % with different locators),
//!   rapid turns, Finished 100% preservation, Unread locator preservation,
//!   deliberate backwards reading, rapid close/quit durability, stale callbacks
//! - Edit-after-display-before-save stale rejection (both new 3rd writer AND
//!   newer counter from an already-known writer) across positions, notes, Keep,
//!   and re-delete
//! - Concurrent highlight note texts (including cleared `None` note) +
//!   independent highlight color edits + disconnected edits durability
//! - Delete vs edited highlight & ancestor book survival, explicit Keep
//!   outliving later highlight deletion, explicit re-delete, descendant-change
//!   stale rejection, and bookmark/vocab/collection/chat survival flows
//! - Independent book & cover availability, delayed cover never blocking
//!   reading, corrupt bytes never treated as deletion, failed download retry,
//!   offline/low-space/disconnected states while keeping downloaded books
//!   usable offline, account/library isolation, normal local-only disabled
//!   behavior, repeated delivery in both orders, zero echo writes, and strict
//!   notification/DTO redaction.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::params;
use serde_json::json;
use tempfile::TempDir;

use crate::commands::books::{query_book, Book};
use crate::dispatch::dispatch;
use crate::error::AppResult;
use crate::host::{boot_with_mcp_config_paths, BootConfig, Core, ShellHost};
use crate::sync::capture::{list_dirty_revisions, load_replica_state};
use crate::sync::controller::{
    CheckIcloudResult, ConfirmSyncResult, LibrarySyncStatusSnapshot, SyncPreviewView,
};
use crate::sync::format::{LibraryId, ObjectKey, Sha256Digest, PROVIDER_MANAGED_DISCLOSURE_ID};
use crate::sync::icloud::simulated_backend::{
    InjectedIcloudBackend, SharedSimulatedIcloudContainer, SimulatedAccountToken,
};
use crate::sync::icloud::IcloudTransferErrorKind;
use crate::sync::identity::load_local_state;
use crate::sync::publish::load_active_destination;
use crate::sync::reader_state::{
    BookDeleteStateView, BookSyncStateView, EntitySurvivalActionResult, EntitySurvivalView,
    HighlightSyncStateView, OpenReadingSessionResult, ReadingPositionsStateView,
    ResolveHighlightNoteResult, ResolveReadingPositionResult,
};
use crate::sync::reconcile::load_download_queue;
use crate::sync::worker::{
    SyncWorkerConfig, SYNC_LIBRARY_UPDATED_EVENT, SYNC_STATUS_CHANGED_EVENT,
};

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

fn fast_worker_config() -> SyncWorkerConfig {
    // Keep background timers quiescent so paired-library tests drive sync
    // deterministically via `sync_now_settled` without racing under heavy CI load.
    SyncWorkerConfig {
        local_edit_debounce: Duration::from_secs(60),
        local_edit_max_delay: Duration::from_secs(60),
        periodic_interval: Duration::from_secs(60),
        shutdown_timeout: Duration::from_secs(2),
        run_launch_pass: false,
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
                r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title></metadata><manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#
            )
            .as_bytes(),
        )
        .unwrap();
        zip.start_file("OEBPS/ch1.xhtml", deflated).unwrap();
        zip.write_all(
            format!(
                r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>{title}</p></body></html>"#
            )
            .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }
    buf
}

fn make_valid_png_bytes() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn write_source_epub(dir: &Path, name: &str, title: &str) -> (String, Vec<u8>) {
    let bytes = make_valid_epub_bytes(title);
    let path = dir.join(name);
    fs::write(&path, &bytes).unwrap();
    (path.to_string_lossy().into_owned(), bytes)
}

async fn sync_now_settled(core: Arc<Core>) -> LibrarySyncStatusSnapshot {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match dispatch(Arc::clone(&core), "library_sync_sync_now", "{}").await {
            Ok(val) => {
                let snap: LibrarySyncStatusSnapshot = serde_json::from_value(val).unwrap();
                if snap.state == "syncing" && std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                return snap;
            }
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

async fn connect_create_new_library(core: &Arc<Core>) -> LibraryId {
    let check_val = dispatch(
        Arc::clone(core),
        "library_sync_check_icloud",
        &json!({ "mode": "auto" }).to_string(),
    )
    .await
    .expect("check_icloud");
    let check: CheckIcloudResult = serde_json::from_value(check_val).unwrap();
    let preview_val = dispatch(
        Arc::clone(core),
        "library_sync_preview",
        &json!({
            "scenario": "empty_destination",
            "inspectionHandle": check.inspection_handle,
        })
        .to_string(),
    )
    .await
    .expect("preview empty_destination");
    let preview: SyncPreviewView = serde_json::from_value(preview_val).unwrap();
    let confirm_val = dispatch(
        Arc::clone(core),
        "library_sync_confirm",
        &json!({
            "previewHandle": preview.preview_handle,
            "decisions": HashMap::<String, String>::new(),
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect("confirm empty_destination");
    let confirm: ConfirmSyncResult = serde_json::from_value(confirm_val).unwrap();
    assert_eq!(confirm.scenario, "empty_destination");
    let dest = load_active_destination(&core.db)
        .unwrap()
        .expect("active destination after create");
    assert_eq!(dest.destination.library_id.as_str(), "default");
    dest.destination.library_id
}

async fn connect_join_existing_library(core: &Arc<Core>, library_id: &LibraryId) {
    let check_val = dispatch(
        Arc::clone(core),
        "library_sync_check_icloud",
        &json!({
            "mode": "auto",
        })
        .to_string(),
    )
    .await
    .expect("check_icloud join");
    let check: CheckIcloudResult = serde_json::from_value(check_val).unwrap();
    let preview_val = dispatch(
        Arc::clone(core),
        "library_sync_preview",
        &json!({
            "scenario": "join_existing_v2",
            "inspectionHandle": check.inspection_handle,
        })
        .to_string(),
    )
    .await
    .expect("preview join_existing_v2");
    let preview: SyncPreviewView = serde_json::from_value(preview_val).unwrap();
    let confirm_val = dispatch(
        Arc::clone(core),
        "library_sync_confirm",
        &json!({
            "previewHandle": preview.preview_handle,
            "decisions": HashMap::<String, String>::new(),
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect("confirm join_existing_v2");
    let confirm: ConfirmSyncResult = serde_json::from_value(confirm_val).unwrap();
    assert_eq!(confirm.scenario, "join_existing_v2");
    let joined_dest = load_active_destination(&core.db)
        .unwrap()
        .expect("active destination after join");
    assert_eq!(&joined_dest.destination.library_id, library_id);
}

struct PairedLibraries {
    _tmp: TempDir,
    container: Arc<SharedSimulatedIcloudContainer>,
    host_a: Arc<RecordingHost>,
    core_a: Arc<Core>,
    _backend_a: Arc<InjectedIcloudBackend>,
    _host_b: Arc<RecordingHost>,
    core_b: Arc<Core>,
    _backend_b: Arc<InjectedIcloudBackend>,
    library_id: LibraryId,
}

impl PairedLibraries {
    async fn new_with_book(title: &str, with_cover: bool) -> (Self, Book) {
        let tmp = TempDir::new().unwrap();
        let container_root = tmp.path().join("icloud-container");
        let container = Arc::new(SharedSimulatedIcloudContainer::new(container_root).unwrap());
        let account_a = SimulatedAccountToken::new("acct-shared-m5c", 1);
        let account_b = SimulatedAccountToken::new("acct-shared-m5c", 2);
        let backend_a = container.device_backend(Some(account_a));
        let backend_b = container.device_backend(Some(account_b));

        let (host_a, core_a) = boot_disposable_core(&tmp.path().join("mac-a"));
        core_a
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_a), Some(false));
        core_a
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));

        let (src_path, _bytes) = write_source_epub(tmp.path(), "book1.epub", title);
        let book_val = dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_path }).to_string(),
        )
        .await
        .expect("import book on A");
        let book: Book = serde_json::from_value(book_val).unwrap();

        if with_cover {
            let png = make_valid_png_bytes();
            let conn = core_a.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE books SET cover_data = ?1 WHERE id = ?2",
                params![png.as_slice(), book.id],
            )
            .unwrap();
        }

        let library_id = connect_create_new_library(&core_a).await;
        container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&core_a)).await;
        container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&core_a)).await;

        let (host_b, core_b) = boot_disposable_core(&tmp.path().join("mac-b"));
        core_b
            .sync_controller
            .inject_test_backend(Arc::clone(&backend_b), Some(false));
        core_b
            .sync_controller
            .set_test_worker_config(Some(fast_worker_config()));
        connect_join_existing_library(&core_b, &library_id).await;
        container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&core_b)).await;

        (
            Self {
                _tmp: tmp,
                container,
                host_a,
                core_a,
                _backend_a: backend_a,
                _host_b: host_b,
                core_b,
                _backend_b: backend_b,
                library_id,
            },
            book,
        )
    }

    async fn exchange_a_then_b(&self) {
        self.container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&self.core_a)).await;
        self.container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&self.core_b)).await;
        self.container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&self.core_a)).await;
    }

    async fn exchange_b_then_a(&self) {
        self.container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&self.core_b)).await;
        self.container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&self.core_a)).await;
        self.container.confirm_all_staged_uploads();
        let _ = sync_now_settled(Arc::clone(&self.core_b)).await;
    }

    fn shutdown_keep_tmp(self) -> TempDir {
        self.core_a.shutdown();
        self.core_b.shutdown();
        self._tmp
    }

    fn shutdown(self) {
        let _tmp = self.shutdown_keep_tmp();
    }
}

fn assert_no_leaked_secrets_or_writer_ids(
    json_str: &str,
    forbidden_substrings: &[&str],
    context: &str,
) {
    for needle in forbidden_substrings {
        assert!(
            !json_str.contains(needle),
            "{context} leaked forbidden substring `{needle}` in payload: {json_str}"
        );
    }
}

// -----------------------------------------------------------------------------
// 1. Normal local-only behavior (disabled build, rapid close/quit durability)
// -----------------------------------------------------------------------------

#[tokio::test]
async fn normal_local_only_session_finished_unread_backwards_and_quit_durability() {
    let tmp = TempDir::new().unwrap();
    let (_host, core) = boot_disposable_core(tmp.path());
    let (src_path, _) = write_source_epub(tmp.path(), "local.epub", "Local Novel");
    let book: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "import_book",
            &json!({ "filePath": src_path }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(book.status, "unread");

    // Open session transitions Unread -> Reading.
    let open1: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open1.opened);
    assert_eq!(open1.book_availability, "ready");
    let sid1 = open1.session_id.clone().unwrap();
    assert_eq!(open1.position.as_ref().unwrap().status, "reading");

    // Rapid turns + deliberate backwards reading + immediate close/shutdown.
    for (pct, cfi) in [
        (10, "epubcfi(/6/2!)"),
        (25, "epubcfi(/6/4!)"),
        (18, "epubcfi(/6/3!)"), // deliberate backwards reading!
    ] {
        dispatch(
            Arc::clone(&core),
            "update_reading_progress",
            &json!({
                "id": book.id,
                "progress": pct,
                "cfi": cfi,
                "sessionId": sid1,
            })
            .to_string(),
        )
        .await
        .unwrap();
    }
    dispatch(
        Arc::clone(&core),
        "sync_close_reading_session",
        &json!({ "sessionId": sid1 }).to_string(),
    )
    .await
    .unwrap();

    // Late callback on closed session MUST be ignored!
    dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 90,
            "cfi": "epubcfi(/6/90!)",
            "sessionId": sid1,
        })
        .to_string(),
    )
    .await
    .unwrap();

    let after_turns = query_book(&core.db, &book.id).unwrap();
    assert_eq!(after_turns.status, "reading");
    assert_eq!(after_turns.progress, 18);
    assert_eq!(after_turns.current_cfi.as_deref(), Some("epubcfi(/6/3!)"));

    // Mark Finished -> 100% preserving locator; reopen stays Finished at 100%.
    dispatch(
        Arc::clone(&core),
        "mark_finished",
        &json!({ "id": book.id }).to_string(),
    )
    .await
    .unwrap();
    let fin = query_book(&core.db, &book.id).unwrap();
    assert_eq!(fin.status, "finished");
    assert_eq!(fin.progress, 100);
    assert_eq!(fin.current_cfi.as_deref(), Some("epubcfi(/6/3!)"));

    let open_fin: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_fin = open_fin.session_id.unwrap();
    // Initial layout & restore callback at same locator must NOT drop Finished!
    dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 18,
            "cfi": "epubcfi(/6/3!)",
            "initialLayout": true,
            "sessionId": sid_fin,
        })
        .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 18,
            "cfi": "epubcfi(/6/3!)",
            "initialLayout": false,
            "sessionId": sid_fin,
        })
        .to_string(),
    )
    .await
    .unwrap();
    let still_fin = query_book(&core.db, &book.id).unwrap();
    assert_eq!(still_fin.status, "finished");
    assert_eq!(still_fin.progress, 100);

    // Mark Unread preserves locator; reopening transitions Unread -> Reading preserving locator!
    dispatch(
        Arc::clone(&core),
        "update_book_status",
        &json!({ "id": book.id, "status": "unread" }).to_string(),
    )
    .await
    .unwrap();
    let unread = query_book(&core.db, &book.id).unwrap();
    assert_eq!(unread.status, "unread");
    assert_eq!(unread.current_cfi.as_deref(), Some("epubcfi(/6/3!)"));

    let open_unread: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_u = open_unread.session_id.unwrap();
    assert_eq!(open_unread.position.as_ref().unwrap().status, "reading");
    assert_eq!(
        open_unread.position.as_ref().unwrap().locator.as_deref(),
        Some("epubcfi(/6/3!)")
    );

    // Rapid unawaited final turn + immediate shutdown preserves final position!
    let _fut = dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 47,
            "cfi": "epubcfi(/6/47!)",
            "sessionId": sid_u,
        })
        .to_string(),
    );
    core.shutdown();
    let final_b = query_book(&core.db, &book.id).unwrap();
    assert_eq!(final_b.progress, 47);
    assert_eq!(final_b.current_cfi.as_deref(), Some("epubcfi(/6/47!)"));
}

// -----------------------------------------------------------------------------
// 2. Two-library open session causal basis, equal % different locator,
//    rapid turns during conflict, stale edit from known writer, no echo
// -----------------------------------------------------------------------------

#[tokio::test]
async fn two_libraries_reading_session_basis_equal_pct_conflict_and_stale_rejection() {
    let pair = PairedLibraries::new_with_book("Dune", true).await;
    let (pair, book) = pair;

    // Mac A opens the book and reads to 20%. Sync to Mac B so both start at 20%.
    let open_a: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_a = open_a.session_id.clone().unwrap();
    dispatch(
        Arc::clone(&pair.core_a),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 20,
            "cfi": "epubcfi(/6/20!)",
            "sessionId": sid_a,
        })
        .to_string(),
    )
    .await
    .unwrap();
    pair.exchange_a_then_b().await;
    assert_eq!(query_book(&pair.core_b.db, &book.id).unwrap().progress, 20);

    // Mac A's reader stays OPEN at 20%!
    // Meanwhile Mac B opens, moves to 40% at locator B, and syncs to Mac A.
    let open_b: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_b = open_b.session_id.clone().unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 40,
            "cfi": "epubcfi(/6/40-mac-b!)",
            "sessionId": sid_b,
        })
        .to_string(),
    )
    .await
    .unwrap();

    pair.host_a.clear();
    pair.exchange_b_then_a().await;
    assert!(
        pair.host_a
            .events()
            .iter()
            .any(|(e, p)| e == SYNC_LIBRARY_UPDATED_EVENT
                && p["bookIds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == book.id.as_str()))),
        "Mac A must receive sync:library-updated for remote position arrival"
    );

    // Before turning a page, Mac A's picker offers BOTH 20% (open session) and 40% (other device).
    let pre_turn_positions: ReadingPositionsStateView = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_reading_positions",
            &json!({ "bookId": book.id, "sessionId": sid_a }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(pre_turn_positions.has_conflict);
    assert_eq!(pre_turn_positions.options.len(), 2);

    // Now Mac A turns pages rapidly from its open session to 40% with a DIFFERENT locator!
    // Must NEVER supersede Mac B's 40% locator and must NEVER error during conflict!
    for (pct, cfi) in [
        (25, "epubcfi(/6/25-mac-a!)"),
        (33, "epubcfi(/6/33-mac-a!)"),
        (40, "epubcfi(/6/40-mac-a!)"),
    ] {
        dispatch(
            Arc::clone(&pair.core_a),
            "update_reading_progress",
            &json!({
                "id": book.id,
                "progress": pct,
                "cfi": cfi,
                "sessionId": sid_a,
            })
            .to_string(),
        )
        .await
        .unwrap();
    }

    // Both 40% positions with DIFFERENT locators MUST be offered distinctly!
    let shown_a: ReadingPositionsStateView = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_reading_positions",
            &json!({ "bookId": book.id, "sessionId": sid_a }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(shown_a.has_conflict);
    assert_eq!(shown_a.options.len(), 2);
    assert!(shown_a
        .options
        .iter()
        .all(|o| o.progress == 40 && o.status == "reading"));
    assert!(shown_a
        .options
        .iter()
        .any(|o| o.locator.as_deref() == Some("epubcfi(/6/40-mac-a!)")));
    assert!(shown_a
        .options
        .iter()
        .any(|o| o.locator.as_deref() == Some("epubcfi(/6/40-mac-b!)")));

    // Verify ZERO raw writer UUIDs leak in DTOs or events!
    let writer_a = load_local_state(&pair.core_a.db).unwrap().writer_id.to_string();
    let writer_b = load_local_state(&pair.core_b.db).unwrap().writer_id.to_string();
    let shown_json = serde_json::to_string(&shown_a).unwrap();
    assert_no_leaked_secrets_or_writer_ids(
        &shown_json,
        &[&writer_a, &writer_b],
        "ReadingPositionsStateView",
    );

    // Edit AFTER display and BEFORE save from the SAME KNOWN WRITER (Mac B advances to 55%)!
    dispatch(
        Arc::clone(&pair.core_b),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 55,
            "cfi": "epubcfi(/6/55-mac-b!)",
            "sessionId": sid_b,
        })
        .to_string(),
    )
    .await
    .unwrap();
    pair.exchange_b_then_a().await;

    let counter_before_stale = load_local_state(&pair.core_a.db).unwrap().counter;
    let stale_res: ResolveReadingPositionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_resolve_reading_position",
            &json!({
                "bookId": book.id,
                "sessionId": sid_a,
                "status": "reading",
                "progress": 40,
                "locator": "epubcfi(/6/40-mac-a!)",
                "shownVersionTokens": shown_a.all_version_tokens,
                "expectedStateToken": shown_a.state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stale_res.status, "stale");
    assert_eq!(
        load_local_state(&pair.core_a.db).unwrap().counter,
        counter_before_stale,
        "stale resolution must not advance local counter"
    );
    let fresh = stale_res.positions.expect("fresh positions returned on stale");
    assert!(fresh.has_conflict);
    assert!(fresh
        .options
        .iter()
        .any(|o| o.progress == 55 && o.locator.as_deref() == Some("epubcfi(/6/55-mac-b!)")));

    // Now Mac A resolves using the FRESH tokens (chooses 40% mac-a explicitly).
    let resolved: ResolveReadingPositionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_resolve_reading_position",
            &json!({
                "bookId": book.id,
                "sessionId": sid_a,
                "status": "reading",
                "progress": 40,
                "locator": "epubcfi(/6/40-mac-a!)",
                "shownVersionTokens": fresh.all_version_tokens,
                "expectedStateToken": fresh.state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resolved.status, "resolved");
    assert!(!resolved.positions.as_ref().unwrap().has_conflict);

    // Sync to Mac B and verify full convergence with zero echo writes!
    pair.exchange_a_then_b().await;
    assert_eq!(
        load_replica_state(&pair.core_a.db).unwrap(),
        load_replica_state(&pair.core_b.db).unwrap()
    );
    let b_a = query_book(&pair.core_a.db, &book.id).unwrap();
    let b_b = query_book(&pair.core_b.db, &book.id).unwrap();
    assert_eq!(b_a.progress, 40);
    assert_eq!(b_b.progress, 40);
    assert_eq!(b_a.current_cfi.as_deref(), Some("epubcfi(/6/40-mac-a!)"));
    assert_eq!(b_b.current_cfi.as_deref(), Some("epubcfi(/6/40-mac-a!)"));
    assert!(list_dirty_revisions(&pair.core_a.db).unwrap().is_empty());
    assert!(list_dirty_revisions(&pair.core_b.db).unwrap().is_empty());

    // Repeated idle syncs produce zero extra publications or counter increments.
    let ca_idle = load_local_state(&pair.core_a.db).unwrap().counter;
    let cb_idle = load_local_state(&pair.core_b.db).unwrap().counter;
    pair.exchange_b_then_a().await;
    assert_eq!(load_local_state(&pair.core_a.db).unwrap().counter, ca_idle);
    assert_eq!(load_local_state(&pair.core_b.db).unwrap().counter, cb_idle);

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 3. Concurrent highlight notes (including cleared note), independent color,
//    stale draft protection, disconnected edit durability & reconnect convergence
// -----------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_highlight_notes_cleared_note_independent_color_and_disconnect() {
    let (pair, book) = PairedLibraries::new_with_book("Foundation", false).await;

    // Create highlight with initial note on A, sync to B.
    let hl_val = dispatch(
        Arc::clone(&pair.core_a),
        "add_highlight",
        &json!({
            "bookId": book.id,
            "cfiRange": "epubcfi(/6/4!/4/2,/1:0,/1:12)",
            "color": "yellow",
            "note": "Initial note",
            "textContent": "Psychohistory",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_id = hl_val["id"].as_str().unwrap().to_string();
    pair.exchange_a_then_b().await;

    // Disconnect Mac A: disconnected edits MUST remain durable and converge on reconnect!
    dispatch(Arc::clone(&pair.core_a), "library_sync_disconnect", "{}")
        .await
        .unwrap();

    // Mac A (disconnected) clears note AND changes color to blue.
    dispatch(
        Arc::clone(&pair.core_a),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_a),
        "update_highlight_color",
        &json!({ "id": hl_id, "color": "blue" }).to_string(),
    )
    .await
    .unwrap();

    // Mac B edits note concurrently to a different text while leaving color yellow.
    dispatch(
        Arc::clone(&pair.core_b),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Mac B secret note text" }).to_string(),
    )
    .await
    .unwrap();
    pair.container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&pair.core_b)).await;

    // Reconnect Mac A to the same library and sync!
    connect_join_existing_library(&pair.core_a, &pair.library_id).await;
    pair.host_a.clear();
    pair.exchange_a_then_b().await;

    // Verify sync:library-updated NEVER leaks private note text!
    let events_json = serde_json::to_string(&pair.host_a.events()).unwrap();
    assert_no_leaked_secrets_or_writer_ids(
        &events_json,
        &["Mac B secret note text", "Psychohistory", "Foundation"],
        "sync:library-updated events",
    );

    // Both Macs MUST see BOTH note variants (cleared None AND "Mac B secret note text")
    // AND the independent color "blue"!
    for core in [&pair.core_a, &pair.core_b] {
        let states: Vec<HighlightSyncStateView> = serde_json::from_value(
            dispatch(
                Arc::clone(core),
                "sync_get_highlight_states",
                &json!({ "highlightIds": [hl_id] }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(states.len(), 1);
        let st = &states[0];
        assert!(st.has_note_conflict);
        assert_eq!(st.color.as_deref(), Some("blue"));
        assert_eq!(st.note_variants.len(), 2);
        assert!(st.note_variants.iter().any(|v| v.value.is_none()));
        assert!(st
            .note_variants
            .iter()
            .any(|v| v.value.as_deref() == Some("Mac B secret note text")));
    }

    // Snapshot displayed note conflict on Mac A.
    let shown: HighlightSyncStateView = serde_json::from_value::<Vec<HighlightSyncStateView>>(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_highlight_states",
            &json!({ "highlightIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap()
    .pop()
    .unwrap();

    // Independent concurrent color change on Mac B MUST NOT falsely stale Mac A's note save!
    dispatch(
        Arc::clone(&pair.core_b),
        "update_highlight_color",
        &json!({ "id": hl_id, "color": "green" }).to_string(),
    )
    .await
    .unwrap();
    pair.exchange_b_then_a().await;

    // Now Mac B also resolves/updates note (newer edit after display on Mac A) -> MUST stale!
    let shown_b: HighlightSyncStateView = serde_json::from_value::<Vec<HighlightSyncStateView>>(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_highlight_states",
            &json!({ "highlightIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap()
    .pop()
    .unwrap();
    let res_b: ResolveHighlightNoteResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_resolve_highlight_note",
            &json!({
                "highlightId": hl_id,
                "note": "Mac B revised note",
                "shownVersionTokens": shown_b.all_note_version_tokens,
                "expectedStateToken": shown_b.note_state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res_b.status, "resolved");
    pair.exchange_b_then_a().await;

    // Mac A's stale save using old shown tokens MUST be rejected atomically!
    let c_before = load_local_state(&pair.core_a.db).unwrap().counter;
    let stale_note: ResolveHighlightNoteResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_resolve_highlight_note",
            &json!({
                "highlightId": hl_id,
                "note": "Combined draft from A",
                "shownVersionTokens": shown.all_note_version_tokens,
                "expectedStateToken": shown.note_state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stale_note.status, "stale");
    assert_eq!(load_local_state(&pair.core_a.db).unwrap().counter, c_before);

    // Save with fresh tokens succeeds and converges across both Macs while preserving color "green"!
    let fresh_hl = stale_note.highlight_state.unwrap();
    let saved: ResolveHighlightNoteResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_resolve_highlight_note",
            &json!({
                "highlightId": hl_id,
                "note": "Combined final draft",
                "shownVersionTokens": fresh_hl.all_note_version_tokens,
                "expectedStateToken": fresh_hl.note_state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(saved.status, "resolved");
    assert_eq!(saved.note.as_deref(), Some("Combined final draft"));

    pair.exchange_a_then_b().await;
    assert_eq!(
        load_replica_state(&pair.core_a.db).unwrap(),
        load_replica_state(&pair.core_b.db).unwrap()
    );
    let hl_b = crate::commands::bookmarks::query_highlights(&pair.core_b.db, &book.id).unwrap();
    assert_eq!(hl_b.len(), 1);
    assert_eq!(hl_b[0].note.as_deref(), Some("Combined final draft"));
    assert_eq!(hl_b[0].color, "green");

    // Normal local note edit works seamlessly once resolved!
    dispatch(
        Arc::clone(&pair.core_b),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Normal follow-up edit" }).to_string(),
    )
    .await
    .unwrap();
    pair.exchange_b_then_a().await;
    let hl_a = crate::commands::bookmarks::query_highlights(&pair.core_a.db, &book.id).unwrap();
    assert_eq!(hl_a[0].note.as_deref(), Some("Normal follow-up edit"));

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 4. Delete vs edited highlight & ancestor book survival, Keep outliving
//    highlight removal, stale re-delete blocked by descendant change, re-delete
// -----------------------------------------------------------------------------

#[tokio::test]
async fn book_and_highlight_deletion_survival_keep_stale_and_redelete() {
    let (pair, book) = PairedLibraries::new_with_book("Hyperion", false).await;

    // Seed one highlight & one collection on both Macs.
    let hl_val = dispatch(
        Arc::clone(&pair.core_a),
        "add_highlight",
        &json!({
            "bookId": book.id,
            "cfiRange": "epubcfi(/6/6!/4/2,/1:0,/1:5)",
            "color": "yellow",
            "note": "Original",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_id = hl_val["id"].as_str().unwrap().to_string();
    let col_val = dispatch(
        Arc::clone(&pair.core_a),
        "create_collection",
        &json!({ "name": "Sci-Fi" }).to_string(),
    )
    .await
    .unwrap();
    let col_id = col_val["id"].as_str().unwrap().to_string();
    pair.exchange_a_then_b().await;

    // Mac A deletes the book (cascading highlight), while Mac B concurrently edits the highlight note!
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": book.id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Edited during delete" }).to_string(),
    )
    .await
    .unwrap();

    // Also test collection survival: Mac A deletes collection while Mac B renames it.
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_collection",
        &json!({ "id": col_id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "rename_collection",
        &json!({ "id": col_id, "name": "Classic Sci-Fi" }).to_string(),
    )
    .await
    .unwrap();

    pair.exchange_a_then_b().await;

    // Both Macs MUST keep book, highlight, and collection alive with survival metadata!
    let book_states: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_book_states",
            &json!({ "bookIds": [book.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let book_surv = book_states[0]
        .survival
        .clone()
        .expect("book must carry deletion survival");
    assert_eq!(book_surv.highlight_count, 1);
    assert!(book_surv
        .causes
        .iter()
        .any(|c| c.kind == "surviving_descendant" && c.descendant_kind.as_deref() == Some("highlight")));

    let hl_survivals: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "highlight", "entityIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(hl_survivals.len(), 1);
    assert!(hl_survivals[0]
        .causes
        .iter()
        .any(|c| c.kind == "concurrent_field_edit" && c.field.as_deref() == Some("note")));

    let col_survivals: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "collection", "entityIds": [col_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(col_survivals.len(), 1);

    // STALE CHECK: Mac B adds a NEW bookmark on the book AFTER Mac A inspected `book_surv`.
    // Mac A's stale re-delete MUST be rejected so the unseen bookmark is NOT deleted!
    let bm_val = dispatch(
        Arc::clone(&pair.core_b),
        "add_bookmark",
        &json!({ "bookId": book.id, "cfi": "epubcfi(/6/8!)", "label": "Important" }).to_string(),
    )
    .await
    .unwrap();
    let bm_id = bm_val["id"].as_str().unwrap().to_string();
    pair.exchange_b_then_a().await;

    let stale_del: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_delete_survived_entity",
            &json!({
                "entityKind": "book",
                "entityId": book.id,
                "expectedStateToken": book_surv.state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stale_del.status, "stale");
    let fresh_book_surv = stale_del.survival.expect("fresh survival on stale delete");
    assert_eq!(fresh_book_surv.bookmark_count, 1);

    // Explicit Keep on the book supersedes its deletion marker!
    let kept: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_keep_entity",
            &json!({
                "entityKind": "book",
                "entityId": book.id,
                "shownDeletionTokens": fresh_book_surv.deletion_version_tokens,
                "expectedStateToken": fresh_book_surv.state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(kept.status, "kept");
    assert!(kept.survival.is_none());

    // Now remove the concurrent highlight AND bookmark that originally saved the book!
    let hl_surv_fresh: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "highlight", "entityIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let del_hl: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_delete_survived_entity",
            &json!({
                "entityKind": "highlight",
                "entityId": hl_id,
                "expectedStateToken": hl_surv_fresh[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(del_hl.status, "deleted");
    dispatch(
        Arc::clone(&pair.core_a),
        "remove_bookmark",
        &json!({ "id": bm_id }).to_string(),
    )
    .await
    .unwrap();

    // Explicitly re-delete the surviving collection too!
    let del_col: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_delete_survived_entity",
            &json!({
                "entityKind": "collection",
                "entityId": col_id,
                "expectedStateToken": col_survivals[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(del_col.status, "deleted");

    // Sync both ways and verify:
    // - Kept book STILL ALIVE on both Macs even after all concurrent children were deleted!
    // - Highlight and collection are deleted on both Macs!
    pair.exchange_a_then_b().await;
    assert!(query_book(&pair.core_a.db, &book.id).is_ok());
    assert!(query_book(&pair.core_b.db, &book.id).is_ok());
    assert!(crate::commands::bookmarks::query_highlights(&pair.core_b.db, &book.id)
        .unwrap()
        .is_empty());
    assert!(crate::commands::collections::query_collections(&pair.core_b.db)
        .unwrap()
        .is_empty());
    assert_eq!(
        load_replica_state(&pair.core_a.db).unwrap(),
        load_replica_state(&pair.core_b.db).unwrap()
    );

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 5. Independent book & cover availability, delayed cover, corrupt bytes
//    never treated as deletion, failed download retry, offline usability
// -----------------------------------------------------------------------------

#[tokio::test]
async fn independent_book_and_cover_availability_corrupt_bytes_retry_and_offline() {
    let tmp = TempDir::new().unwrap();
    let container_root = tmp.path().join("icloud-container");
    let container = Arc::new(SharedSimulatedIcloudContainer::new(container_root).unwrap());
    let account_a = SimulatedAccountToken::new("acct-avail", 1);
    let account_b = SimulatedAccountToken::new("acct-avail", 2);
    let backend_a = container.device_backend(Some(account_a));
    let backend_b = container.device_backend(Some(account_b));

    let (_host_a, core_a) = boot_disposable_core(&tmp.path().join("mac-a"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    // Seed Book 0 so the shared library exists remotely, connect Mac A & Mac B,
    // then import Book 1 ("Neuromancer" with embedded cover) on Mac A while
    // blocking Book 1's book & cover blobs on Mac B so we exercise real
    // post-join delayed/failed downloads, independent cover recovery, corrupt
    // local bytes, retry, and offline availability!
    let (seed_path, _) = write_source_epub(tmp.path(), "seed.epub", "Seed Book");
    let _seed_book: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": seed_path }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    let library_id = connect_create_new_library(&core_a).await;
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;

    let (host_b, core_b) = boot_disposable_core(&tmp.path().join("mac-b"));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    connect_join_existing_library(&core_b, &library_id).await;
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_b)).await;

    let (src_path, expected_book_bytes) = write_source_epub(tmp.path(), "avail.epub", "Neuromancer");
    let cover_bytes = make_valid_png_bytes();
    // Write a valid EPUB WITH embedded cover so `import_book` captures both file_ref & cover_ref!
    let epub_with_cover = {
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
                br#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Neuromancer</dc:title><meta name="cover" content="cover-img"/></metadata><manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/><item id="cover-img" href="cover.png" media-type="image/png" properties="cover-image"/></manifest><spine><itemref idref="c1"/></spine></package>"#,
            )
            .unwrap();
            zip.start_file("OEBPS/ch1.xhtml", deflated).unwrap();
            zip.write_all(
                br#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Neuromancer</p></body></html>"#,
            )
            .unwrap();
            zip.start_file("OEBPS/cover.png", stored).unwrap();
            zip.write_all(&cover_bytes).unwrap();
            zip.finish().unwrap();
        }
        buf
    };
    let _ = expected_book_bytes;
    fs::write(&src_path, &epub_with_cover).unwrap();
    let expected_book_bytes = epub_with_cover;

    let book: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_path }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(book.cover_data.is_some(), "imported EPUB must carry cover_data");

    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;

    let book_digest = Sha256Digest::from_bytes(&expected_book_bytes);
    let cover_digest = Sha256Digest::from_bytes(&cover_bytes);
    let book_blob_key = ObjectKey::blob(library_id.clone(), book_digest);
    let cover_blob_key = ObjectKey::blob(library_id.clone(), cover_digest);

    // Block BOTH book and cover downloads on Mac B first (simulate book verification fail + delayed cover).
    backend_b.set_download_error(
        &book_blob_key,
        IcloudTransferErrorKind::CoordinatorFailed,
        "simulated corrupt book bytes",
    );
    backend_b.set_download_error(
        &cover_blob_key,
        IcloudTransferErrorKind::Transient,
        "simulated delayed cover",
    );

    let _ = sync_now_settled(Arc::clone(&core_b)).await;

    // Book row MUST exist (never treated as deletion!), book failed, cover failed independently!
    assert!(query_book(&core_b.db, &book.id).is_ok());
    let states_fail: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_get_book_states",
            &json!({ "bookIds": [book.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(states_fail[0].book_availability, "failed");
    assert_eq!(states_fail[0].cover_availability, "failed");

    // Opening unavailable book MUST refuse opening and MUST NOT flip Unread -> Reading!
    let open_blocked: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!open_blocked.opened);
    assert!(open_blocked.session_id.is_none());
    assert_eq!(open_blocked.book_availability, "failed");
    assert_eq!(query_book(&core_b.db, &book.id).unwrap().status, "unread");

    // Clear ONLY the book download error while keeping the cover delayed!
    backend_b.clear_download_error(&book_blob_key);
    host_b.clear();
    let _ = dispatch(
        Arc::clone(&core_b),
        "library_sync_retry_book",
        &json!({ "bookId": book.id }).to_string(),
    )
    .await
    .unwrap();

    // Book is now READY & openable even while cover is STILL missing/failed!
    let states_book_ready: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_get_book_states",
            &json!({ "bookIds": [book.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(states_book_ready[0].book_availability, "ready");
    assert_ne!(states_book_ready[0].cover_availability, "ready");

    let open_ok: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open_ok.opened);
    let sid_b = open_ok.session_id.unwrap();
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({
            "id": book.id,
            "progress": 33,
            "cfi": "epubcfi(/6/33!)",
            "sessionId": sid_b,
        })
        .to_string(),
    )
    .await
    .unwrap();

    // Now unblock cover download and retry -> cover installs independently WITHOUT
    // resetting reading state or touching the open book file!
    backend_b.clear_download_error(&cover_blob_key);
    host_b.clear();
    let _ = dispatch(
        Arc::clone(&core_b),
        "library_sync_retry_book",
        &json!({ "bookId": book.id }).to_string(),
    )
    .await
    .unwrap();

    let states_all_ready: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_get_book_states",
            &json!({ "bookIds": [book.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(states_all_ready[0].book_availability, "ready");
    assert_eq!(states_all_ready[0].cover_availability, "ready");
    assert_eq!(query_book(&core_b.db, &book.id).unwrap().progress, 33);
    assert!(
        host_b.events().iter().any(|(e, p)| e == SYNC_LIBRARY_UPDATED_EVENT
            && p["coverBookIds"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == book.id.as_str()))),
        "delayed cover arrival must emit coverBookIds for affected card"
    );

    // Verify downloaded book bytes match Mac A byte-for-byte!
    let b_row = query_book(&core_b.db, &book.id).unwrap();
    let b_bytes = fs::read(core_b.db.resolve_path(&b_row.file_path)).unwrap();
    assert_eq!(b_bytes, expected_book_bytes);

    // Corrupt local book bytes IN PLACE (keeping EXACT same byte length!) ->
    // strict SHA-256 verification on open MUST refuse to open and mark failed (never deleted!).
    let mut tampered = b_bytes.clone();
    tampered[0] ^= 0xFF;
    fs::write(core_b.db.resolve_path(&b_row.file_path), &tampered).unwrap();
    let open_corrupt: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!open_corrupt.opened);
    assert_eq!(open_corrupt.book_availability, "failed");
    assert_eq!(
        open_corrupt.error_code.as_deref(),
        Some("verification_failed")
    );
    assert!(query_book(&core_b.db, &book.id).is_ok());

    // Retry download repairs the corrupted file cleanly!
    let _ = dispatch(
        Arc::clone(&core_b),
        "library_sync_retry_book",
        &json!({ "bookId": book.id }).to_string(),
    )
    .await
    .unwrap();
    let repaired_bytes = fs::read(core_b.db.resolve_path(&b_row.file_path)).unwrap();
    assert_eq!(repaired_bytes, expected_book_bytes);

    // Disconnect Mac B -> downloaded book MUST STILL be ready & openable offline!
    dispatch(Arc::clone(&core_b), "library_sync_disconnect", "{}")
        .await
        .unwrap();
    let offline_open: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(offline_open.opened);
    assert_eq!(offline_open.book_availability, "ready");
    assert!(
        load_download_queue(
            &core_b.db,
            &crate::sync::publish::DestinationKey {
                provider: "icloud".into(),
                account_id: "acct-avail".into(),
                library_id: library_id.clone(),
            }
        )
        .unwrap_or_default()
        .is_empty()
    );

    // Verify status notifications contain zero leaked paths or book titles.
    let status_events: Vec<_> = host_b
        .events()
        .into_iter()
        .filter(|(e, _)| e == SYNC_STATUS_CHANGED_EVENT || e == SYNC_LIBRARY_UPDATED_EVENT)
        .collect();
    let status_json = serde_json::to_string(&status_events).unwrap();
    assert_no_leaked_secrets_or_writer_ids(
        &status_json,
        &["Neuromancer", "icloud-container", "acct-avail"],
        "sync events",
    );

    core_a.shutdown();
    core_b.shutdown();
}

// -----------------------------------------------------------------------------
// 6. Repeated delivery in both orders + 3rd writer stale check + bookmark/vocab/chat survivals
// -----------------------------------------------------------------------------

#[tokio::test]
async fn both_delivery_orders_third_writer_stale_and_all_survival_entity_kinds() {
    let (pair, book) = PairedLibraries::new_with_book("Snow Crash", false).await;

    // Seed bookmark, vocab word, and chat on Mac A and sync to Mac B.
    let bm_val = dispatch(
        Arc::clone(&pair.core_a),
        "add_bookmark",
        &json!({ "bookId": book.id, "cfi": "epubcfi(/6/12!)", "label": "Metaverse" }).to_string(),
    )
    .await
    .unwrap();
    let bm_id = bm_val["id"].as_str().unwrap().to_string();
    let vocab_val = dispatch(
        Arc::clone(&pair.core_a),
        "add_vocab_word",
        &json!({
            "bookId": book.id,
            "word": "avatar",
            "definition": "digital persona",
            "cfi": "epubcfi(/6/12!)",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let vocab_id = vocab_val["id"].as_str().unwrap().to_string();
    let chat_val = dispatch(
        Arc::clone(&pair.core_a),
        "create_chat",
        &json!({ "bookId": book.id, "title": "Discussion" }).to_string(),
    )
    .await
    .unwrap();
    let chat_id = chat_val["id"].as_str().unwrap().to_string();
    pair.exchange_a_then_b().await;

    // Concurrent delete on Mac A vs edit/review/message on Mac B across vocab & chat!
    dispatch(
        Arc::clone(&pair.core_a),
        "remove_vocab_word",
        &json!({ "id": vocab_id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_vocab_mastery",
        &json!({ "id": vocab_id, "mastery": "learning" }).to_string(),
    )
    .await
    .unwrap();

    dispatch(
        Arc::clone(&pair.core_a),
        "delete_chat",
        &json!({ "chatId": chat_id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "save_chat_message",
        &json!({ "chatId": chat_id, "role": "user", "content": "Hello Hiro" }).to_string(),
    )
    .await
    .unwrap();

    // Deliver B -> A first, then A -> B, then repeat!
    pair.exchange_b_then_a().await;
    pair.exchange_a_then_b().await;
    assert_eq!(
        load_replica_state(&pair.core_a.db).unwrap(),
        load_replica_state(&pair.core_b.db).unwrap()
    );

    // Vocab and chat survive with accurate survival causes on both Macs.
    let vocab_surv: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "vocab_word", "entityIds": [vocab_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(vocab_surv.len(), 1);

    let chat_surv: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "chat", "entityIds": [chat_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(chat_surv.len(), 1);
    assert_eq!(chat_surv[0].chat_count, 1);

    // Keep vocab word & re-delete chat -> verify convergence in reverse order!
    let kept_vocab: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_keep_entity",
            &json!({
                "entityKind": "vocab_word",
                "entityId": vocab_id,
                "shownDeletionTokens": vocab_surv[0].deletion_version_tokens,
                "expectedStateToken": vocab_surv[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(kept_vocab.status, "kept");

    let del_chat: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_delete_survived_entity",
            &json!({
                "entityKind": "chat",
                "entityId": chat_id,
                "expectedStateToken": chat_surv[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(del_chat.status, "deleted");

    // Bookmark clean delete works normally.
    dispatch(
        Arc::clone(&pair.core_a),
        "remove_bookmark",
        &json!({ "id": bm_id }).to_string(),
    )
    .await
    .unwrap();

    pair.exchange_a_then_b().await;
    assert_eq!(
        load_replica_state(&pair.core_a.db).unwrap(),
        load_replica_state(&pair.core_b.db).unwrap()
    );
    assert_eq!(
        crate::commands::vocab::query_vocab_words(&pair.core_b.db, &book.id)
            .unwrap()
            .len(),
        1
    );
    assert!(crate::commands::chats::query_chats(&pair.core_b.db, &book.id)
        .unwrap()
        .is_empty());

    // Now test a 3rd writer (Mac C) arriving after Mac A displays a position conflict -> stale!
    let open_a: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_a = open_a.session_id.unwrap();
    let open_b: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_b = open_b.session_id.unwrap();

    dispatch(
        Arc::clone(&pair.core_a),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 15, "cfi": "epubcfi(/6/15!)", "sessionId": sid_a })
            .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 30, "cfi": "epubcfi(/6/30!)", "sessionId": sid_b })
            .to_string(),
    )
    .await
    .unwrap();
    pair.exchange_a_then_b().await;

    let shown_before_c: ReadingPositionsStateView = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_reading_positions",
            &json!({ "bookId": book.id, "sessionId": sid_a }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(shown_before_c.options.len(), 2);

    // Join Mac C, open book (does not resolve conflict), turn to 70% -> 3rd concurrent variant!
    let account_c = SimulatedAccountToken::new("acct-shared-m5c", 3);
    let backend_c = pair.container.device_backend(Some(account_c));
    let (_host_c, core_c) = boot_disposable_core(&pair._tmp.path().join("mac-c"));
    core_c
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_c), Some(false));
    core_c
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    connect_join_existing_library(&core_c, &pair.library_id).await;
    let open_c: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_c),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid_c = open_c.session_id.unwrap();
    dispatch(
        Arc::clone(&core_c),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 70, "cfi": "epubcfi(/6/70!)", "sessionId": sid_c })
            .to_string(),
    )
    .await
    .unwrap();
    pair.container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_c)).await;
    pair.container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&pair.core_a)).await;

    // Mac A's choice using only the 2 previously shown versions MUST be rejected as stale!
    let stale_c: ResolveReadingPositionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_resolve_reading_position",
            &json!({
                "bookId": book.id,
                "sessionId": sid_a,
                "status": "reading",
                "progress": 15,
                "locator": "epubcfi(/6/15!)",
                "shownVersionTokens": shown_before_c.all_version_tokens,
                "expectedStateToken": shown_before_c.state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stale_c.status, "stale");
    assert_eq!(stale_c.positions.unwrap().options.len(), 3);

    core_c.shutdown();
    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 7. Low-space / offline waiting state vs downloaded offline readability + account isolation
// -----------------------------------------------------------------------------

#[tokio::test]
async fn low_space_offline_states_and_account_isolation_preserved() {
    let (pair, book_downloaded) = PairedLibraries::new_with_book("Downloaded Book", false).await;

    // Import a second book on Mac A; simulate offline error on Mac B for Book 2's blob.
    let (src2, bytes2) = write_source_epub(pair._tmp.path(), "book2.epub", "Remote Pending Book");
    let book_remote: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "import_book",
            &json!({ "filePath": src2 }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    pair.container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&pair.core_a)).await;
    pair.container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&pair.core_a)).await;

    let blob2 = ObjectKey::blob(pair.library_id.clone(), Sha256Digest::from_bytes(&bytes2));
    pair._backend_b.set_download_error(
        &blob2,
        IcloudTransferErrorKind::Offline,
        "offline during download",
    );
    let _ = sync_now_settled(Arc::clone(&pair.core_b)).await;

    let states: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_book_states",
            &json!({ "bookIds": [book_downloaded.id, book_remote.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let st_dl = states.iter().find(|s| s.book_id == book_downloaded.id).unwrap();
    let st_rem = states.iter().find(|s| s.book_id == book_remote.id).unwrap();
    assert_eq!(st_dl.book_availability, "ready");
    assert_eq!(st_rem.book_availability, "offline");

    // Switch fault to low_disk_space -> Book 2 reports low_space while Book 1 stays ready!
    pair._backend_b.set_download_error(
        &blob2,
        IcloudTransferErrorKind::LowDiskSpace,
        "low_disk_space",
    );
    let _ = dispatch(
        Arc::clone(&pair.core_b),
        "library_sync_retry_book",
        &json!({ "bookId": book_remote.id }).to_string(),
    )
    .await
    .unwrap();
    let states_ls: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_book_states",
            &json!({ "bookIds": [book_downloaded.id, book_remote.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        states_ls
            .iter()
            .find(|s| s.book_id == book_downloaded.id)
            .unwrap()
            .book_availability,
        "ready"
    );
    assert_eq!(
        states_ls
            .iter()
            .find(|s| s.book_id == book_remote.id)
            .unwrap()
            .book_availability,
        "low_space"
    );

    // Account isolation check: disconnect Mac B, switch Apple account to a
    // different account -> previewing another account MUST refuse switching
    // while retained history exists (M5b isolation invariant preserved!).
    dispatch(Arc::clone(&pair.core_b), "library_sync_disconnect", "{}")
        .await
        .unwrap();
    pair._backend_b
        .set_account(Some(SimulatedAccountToken::new("acct-other-m5c", 99)));
    let check_other: CheckIcloudResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "library_sync_check_icloud",
            &json!({ "mode": "auto" }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let prev_other: Result<serde_json::Value, _> = dispatch(
        Arc::clone(&pair.core_b),
        "library_sync_preview",
        &json!({
            "scenario": "join_existing_v2",
            "inspectionHandle": check_other.inspection_handle,
            "accountSwitchApproved": true,
        })
        .to_string(),
    )
    .await;
    match prev_other {
        Ok(val) => {
            let preview: SyncPreviewView = serde_json::from_value(val).unwrap();
            assert!(
                !preview.can_commit
                    && preview
                        .blockers
                        .iter()
                        .any(|b| b.code == "cross_destination_history_blocked"),
                "M5b account/library history isolation refusal must remain intact: {preview:?}"
            );
        }
        Err(err) => {
            assert_eq!(
                err.to_string(),
                "sync_error:cross_destination_history_blocked",
                "M5b account/library history isolation must refuse cross-account switch"
            );
        }
    }

    // Even while disconnected, Book 1 stays ready & Book 2 shows disconnected!
    let states_disc: Vec<BookSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_book_states",
            &json!({ "bookIds": [book_downloaded.id, book_remote.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        states_disc
            .iter()
            .find(|s| s.book_id == book_downloaded.id)
            .unwrap()
            .book_availability,
        "ready"
    );
    assert_eq!(
        states_disc
            .iter()
            .find(|s| s.book_id == book_remote.id)
            .unwrap()
            .book_availability,
        "disconnected"
    );

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 8. Ordinary delete refusal for survivors, stale child arrival, and filtered lemma delete
// -----------------------------------------------------------------------------

#[tokio::test]
async fn ordinary_deletes_refuse_survivors_stale_descendants_and_hidden_lemma_survivors() {
    let (pair, book1) = PairedLibraries::new_with_book("Ordinary Delete One", false).await;

    // Import a second book so we can test cross-book lemma deletion when a hidden book has a survivor.
    let (src2, _) = write_source_epub(pair._tmp.path(), "ord2.epub", "Ordinary Delete Two");
    let book2: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "import_book",
            &json!({ "filePath": src2 }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let hl1 = dispatch(
        Arc::clone(&pair.core_a),
        "add_highlight",
        &json!({
            "bookId": book1.id,
            "cfiRange": "epubcfi(/6/4!/2/1:0)",
            "color": "yellow",
            "note": "Initial note",
            "textContent": "Passage",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl1_id = hl1["id"].as_str().unwrap().to_string();

    // Same lemma "sonder" in both book2 and a third book (book3), so deleting
    // book1 later does not affect book2/book3's lemma encounters.
    let (src3, _) = write_source_epub(pair._tmp.path(), "ord3.epub", "Ordinary Delete Three");
    let book3: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "import_book",
            &json!({ "filePath": src3 }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let v1 = dispatch(
        Arc::clone(&pair.core_a),
        "add_vocab_word",
        &json!({
            "bookId": book2.id,
            "word": "sonder",
            "definition": "realization",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let v2 = dispatch(
        Arc::clone(&pair.core_a),
        "add_vocab_word",
        &json!({
            "bookId": book3.id,
            "word": "sonder",
            "definition": "realization in book 3",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let _v1_id = v1["id"].as_str().unwrap().to_string();
    let v2_id = v2["id"].as_str().unwrap().to_string();
    pair.exchange_a_then_b().await;

    // 1. Capture book2's causal delete_state_token via sync_get_book_delete_state before a new child highlight arrives.
    let b2_delete_before: BookDeleteStateView = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_a),
            "sync_get_book_delete_state",
            &json!({ "bookId": book2.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let stale_token = b2_delete_before.delete_state_token.clone();
    assert!(!stale_token.is_empty());

    // A new highlight arrives on book2 from Mac B!
    dispatch(
        Arc::clone(&pair.core_b),
        "add_highlight",
        &json!({
            "bookId": book2.id,
            "cfiRange": "epubcfi(/6/6!/2/1:0)",
            "color": "blue",
            "textContent": "Unseen new highlight",
        })
        .to_string(),
    )
    .await
    .unwrap();
    pair.exchange_b_then_a().await;

    // Ordinary delete_book with the stale delete token MUST refuse with sync_error:delete_stale!
    let stale_err = dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({
            "id": book2.id,
            "expectedDeleteToken": stale_token,
        })
        .to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(stale_err.to_string(), "sync_error:delete_stale");
    assert!(query_book(&pair.core_a.db, &book2.id).is_ok());

    // 2. Make hl1 survive deletion AND make v2 (in book2) survive deletion while v1 (in book1) does NOT.
    dispatch(
        Arc::clone(&pair.core_a),
        "remove_highlight",
        &json!({ "id": hl1_id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_highlight_note",
        &json!({ "id": hl1_id, "note": "Edited concurrently" }).to_string(),
    )
    .await
    .unwrap();

    dispatch(
        Arc::clone(&pair.core_a),
        "remove_vocab_word",
        &json!({ "id": v2_id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_vocab_mastery",
        &json!({ "id": v2_id, "mastery": "mastered" }).to_string(),
    )
    .await
    .unwrap();

    // Also make book1 itself survive deletion via a concurrent bookmark on Mac B.
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": book1.id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "add_bookmark",
        &json!({ "bookId": book1.id, "cfi": "epubcfi(/6/8!)", "label": "Survivor" }).to_string(),
    )
    .await
    .unwrap();
    pair.exchange_a_then_b().await;

    // Ordinary delete_book on surviving book1 MUST refuse!
    let surv_book_err = dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": book1.id }).to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(surv_book_err.to_string(), "sync_error:survival_review_required");
    assert!(query_book(&pair.core_a.db, &book1.id).is_ok());

    // Ordinary remove_highlight on surviving hl1 MUST refuse!
    let surv_hl_err = dispatch(
        Arc::clone(&pair.core_a),
        "remove_highlight",
        &json!({ "id": hl1_id }).to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(surv_hl_err.to_string(), "sync_error:survival_review_required");

    // Ordinary remove_vocab_lemma("sonder") MUST refuse ALL rows because v2 in book2 is an unreviewed survivor!
    let surv_lemma_err = dispatch(
        Arc::clone(&pair.core_a),
        "remove_vocab_lemma",
        &json!({ "word": "sonder" }).to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        surv_lemma_err.to_string(),
        "sync_error:survival_review_required"
    );
    assert_eq!(
        crate::commands::vocab::query_vocab_words(&pair.core_a.db, &book2.id)
            .unwrap()
            .len(),
        1,
        "non-surviving encounter in book2 must not be partially deleted when lemma delete is refused"
    );
    assert_eq!(
        crate::commands::vocab::query_vocab_words(&pair.core_a.db, &book3.id)
            .unwrap()
            .len(),
        1,
        "hidden surviving encounter in book3 must remain intact"
    );

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 9. Child-first deletion prunes newly suppressed ancestor book atomically (offline + restart)
// -----------------------------------------------------------------------------

#[tokio::test]
async fn child_first_deletion_suppresses_ancestor_book_consistent_with_projection_after_restart() {
    let (pair, book) = PairedLibraries::new_with_book("Child First Book", false).await;

    // Mac A deletes book while Mac B adds a highlight (the sole reason book survives).
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": book.id }).to_string(),
    )
    .await
    .unwrap();
    let hl_val = dispatch(
        Arc::clone(&pair.core_b),
        "add_highlight",
        &json!({
            "bookId": book.id,
            "cfiRange": "epubcfi(/6/6!/2/1:0)",
            "color": "green",
            "textContent": "Sole survivor child",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_id = hl_val["id"].as_str().unwrap().to_string();
    pair.exchange_a_then_b().await;

    // Confirm book survives on Mac B because of hl_id, and record its file path.
    let book_row = query_book(&pair.core_b.db, &book.id).unwrap();
    let book_abs = pair.core_b.db.resolve_path(&book_row.file_path);
    assert!(book_abs.exists());

    // Disconnect Mac B so we verify offline consistency too!
    dispatch(Arc::clone(&pair.core_b), "library_sync_disconnect", "{}")
        .await
        .unwrap();

    // User deletes the highlight FIRST without choosing Keep on the book.
    dispatch(
        Arc::clone(&pair.core_b),
        "remove_highlight",
        &json!({ "id": hl_id }).to_string(),
    )
    .await
    .unwrap();

    // Replica projection MUST suppress the book, AND SQLite MUST match immediately!
    let proj = load_replica_state(&pair.core_b.db).unwrap().project();
    assert!(
        !proj.books.contains_key(&book.id),
        "M2 replica projection must suppress book once its sole surviving child is deleted"
    );
    assert!(
        query_book(&pair.core_b.db, &book.id).is_err(),
        "SQLite books row must be pruned atomically on child-first deletion"
    );
    assert!(
        !book_abs.exists(),
        "unreferenced book file should be cleaned up after ancestor suppression"
    );

    // Restart Mac B from disk (keeping TempDir alive!) and verify SQLite and projection still agree!
    let writer_b_before = load_local_state(&pair.core_b.db).unwrap().writer_id;
    let mac_b_dir = pair._tmp.path().join("mac-b");
    let _tmp_keep = pair.shutdown_keep_tmp();
    let (_host_b2, core_b2) = boot_disposable_core(&mac_b_dir);
    assert_eq!(
        load_local_state(&core_b2.db).unwrap().writer_id,
        writer_b_before,
        "restart must reopen the exact same SQLite database"
    );
    let proj_after_restart = load_replica_state(&core_b2.db).unwrap().project();
    assert!(!proj_after_restart.books.contains_key(&book.id));
    assert!(query_book(&core_b2.db, &book.id).is_err());
    core_b2.shutdown();
}

// -----------------------------------------------------------------------------
// 10. Queued rapid turns + immediate close/shutdown stay durable via dispatch ordering
// -----------------------------------------------------------------------------

#[tokio::test]
async fn queued_dispatch_turns_and_close_before_shutdown_persist_final_position() {
    let tmp = tempfile::tempdir().unwrap();
    let (_host, core) = boot_disposable_core(tmp.path());
    let (src, _) = write_source_epub(tmp.path(), "rapid.epub", "Rapid Shutdown Book");
    let book: Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "import_book",
            &json!({ "filePath": src }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    let open: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid = open.session_id.unwrap();

    // Enqueue 3 rapid turns + close back-to-back without awaiting between turns,
    // mirroring immediate window close / quit on the ordered write queue.
    let f1 = dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 10, "cfi": "epubcfi(/6/10!)", "sessionId": sid })
            .to_string(),
    );
    let f2 = dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 25, "cfi": "epubcfi(/6/25!)", "sessionId": sid })
            .to_string(),
    );
    let f3 = dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 44, "cfi": "epubcfi(/6/44!)", "sessionId": sid })
            .to_string(),
    );
    let f_close = dispatch(
        Arc::clone(&core),
        "sync_close_reading_session",
        &json!({ "sessionId": sid }).to_string(),
    );
    let (r1, r2, r3, r_close) = tokio::join!(f1, f2, f3, f_close);
    r1.unwrap();
    r2.unwrap();
    r3.unwrap();
    r_close.unwrap();

    // Late turn after close MUST be ignored!
    dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &json!({ "id": book.id, "progress": 5, "cfi": "epubcfi(/6/5!)", "sessionId": sid })
            .to_string(),
    )
    .await
    .unwrap();

    core.shutdown();

    let (_host2, core2) = boot_disposable_core(tmp.path());
    let reloaded = query_book(&core2.db, &book.id).unwrap();
    assert_eq!(reloaded.progress, 44);
    assert_eq!(reloaded.current_cfi.as_deref(), Some("epubcfi(/6/44!)"));
    core2.shutdown();
}

// -----------------------------------------------------------------------------
// 11. Corrupt file on disconnected Mac must not reinsert obsolete download queue rows
// -----------------------------------------------------------------------------

#[tokio::test]
async fn corrupt_file_when_disconnected_does_not_reinsert_download_queue_row() {
    let (pair, book) = PairedLibraries::new_with_book("Corrupt Disconnected", false).await;

    // Disconnect Mac B, then corrupt the local book bytes on disk.
    dispatch(Arc::clone(&pair.core_b), "library_sync_disconnect", "{}")
        .await
        .unwrap();
    let row = query_book(&pair.core_b.db, &book.id).unwrap();
    let abs = pair.core_b.db.resolve_path(&row.file_path);
    let mut bytes = fs::read(&abs).unwrap();
    bytes[0] ^= 0xFF;
    fs::write(&abs, &bytes).unwrap();

    let open: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!open.opened);
    assert_eq!(open.book_availability, "failed");
    assert_eq!(open.error_code.as_deref(), Some("verification_failed"));

    let queue_count: i64 = pair
        .core_b
        .db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_download_queue", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        queue_count, 0,
        "disconnected open_reading_session must never insert download queue rows"
    );

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 12. Causal-only delete tokens: non-projected competing highlight note variant
//     invalidates book & highlight delete tokens even when SQL rows stay identical
// -----------------------------------------------------------------------------

#[tokio::test]
async fn causal_delete_tokens_catch_non_projected_competing_note_and_normal_color_edits() {
    let (pair, book) = PairedLibraries::new_with_book("Causal Delete Token Book", false).await;

    let hl_val = dispatch(
        Arc::clone(&pair.core_a),
        "add_highlight",
        &json!({
            "bookId": book.id,
            "cfiRange": "epubcfi(/6/4!/2/1:0)",
            "color": "yellow",
            "note": "Initial note",
            "textContent": "Passage",
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_id = hl_val["id"].as_str().unwrap().to_string();
    pair.exchange_a_then_b().await;

    // Pick whichever Mac has the lexicographically larger writer UUID so its
    // concurrent note edit wins scalar projection, leaving projected SQL
    // `highlights.note` unchanged when the smaller writer's competing note merges in!
    let writer_a = load_local_state(&pair.core_a.db).unwrap().writer_id;
    let writer_b = load_local_state(&pair.core_b.db).unwrap().writer_id;
    let (winner, loser, a_is_winner) = if writer_a > writer_b {
        (Arc::clone(&pair.core_a), Arc::clone(&pair.core_b), true)
    } else {
        (Arc::clone(&pair.core_b), Arc::clone(&pair.core_a), false)
    };

    // Winner edits note locally and opens delete confirmation (pinning book & highlight tokens).
    dispatch(
        Arc::clone(&winner),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Winner note" }).to_string(),
    )
    .await
    .unwrap();

    let sql_before: (String, Option<String>, i64) = winner
        .db
        .reader()
        .query_row(
            "SELECT color, note, updated_at FROM highlights WHERE id = ?1",
            params![hl_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let book_del_before: BookDeleteStateView = serde_json::from_value(
        dispatch(
            Arc::clone(&winner),
            "sync_get_book_delete_state",
            &json!({ "bookId": book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let hl_states_before: Vec<HighlightSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&winner),
            "sync_get_highlight_states",
            &json!({ "highlightIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let stale_book_token = book_del_before.delete_state_token.clone();
    let stale_hl_token = hl_states_before[0].delete_state_token.clone();
    assert!(!stale_book_token.is_empty());
    assert!(!stale_hl_token.is_empty());

    // Concurrently, the smaller writer edits the highlight note (losing projection tie-break)
    // and syncs into the winner.
    dispatch(
        Arc::clone(&loser),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Loser competing note" }).to_string(),
    )
    .await
    .unwrap();
    if a_is_winner {
        pair.exchange_b_then_a().await;
    } else {
        pair.exchange_a_then_b().await;
    }

    // Projected SQL row on winner stayed identical ("Winner note", "yellow", same updated_at),
    // yet causal sync state now holds an unseen competing note candidate!
    let sql_after: (String, Option<String>, i64) = winner
        .db
        .reader()
        .query_row(
            "SELECT color, note, updated_at FROM highlights WHERE id = ?1",
            params![hl_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(sql_after, sql_before, "projected SQL row must be identical");

    let counter_before = load_local_state(&winner.db).unwrap().counter;

    // 1. Stale delete_book MUST refuse with sync_error:delete_stale and mutate nothing!
    let book_err = dispatch(
        Arc::clone(&winner),
        "delete_book",
        &json!({
            "id": book.id,
            "expectedDeleteToken": stale_book_token,
        })
        .to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(book_err.to_string(), "sync_error:delete_stale");
    assert!(query_book(&winner.db, &book.id).is_ok());
    assert_eq!(load_local_state(&winner.db).unwrap().counter, counter_before);

    // 2. Stale remove_highlight MUST refuse with sync_error:delete_stale and mutate nothing!
    let hl_err = dispatch(
        Arc::clone(&winner),
        "remove_highlight",
        &json!({
            "id": hl_id,
            "expectedDeleteToken": stale_hl_token,
        })
        .to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(hl_err.to_string(), "sync_error:delete_stale");
    assert_eq!(
        crate::commands::bookmarks::query_highlights(&winner.db, &book.id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(load_local_state(&winner.db).unwrap().counter, counter_before);

    // 3. Normal non-conflicting color edit (zero lifecycle conflict) also invalidates
    //    highlight delete_state_token; fresh token then deletes cleanly!
    let hl_states_mid: Vec<HighlightSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&winner),
            "sync_get_highlight_states",
            &json!({ "highlightIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(hl_states_mid[0].note_variants.len(), 2);
    let token_before_color = hl_states_mid[0].delete_state_token.clone();

    dispatch(
        Arc::clone(&winner),
        "update_highlight_color",
        &json!({ "id": hl_id, "color": "blue" }).to_string(),
    )
    .await
    .unwrap();
    let color_stale_err = dispatch(
        Arc::clone(&winner),
        "remove_highlight",
        &json!({
            "id": hl_id,
            "expectedDeleteToken": token_before_color,
        })
        .to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(color_stale_err.to_string(), "sync_error:delete_stale");
    assert_eq!(
        crate::commands::bookmarks::query_highlights(&winner.db, &book.id)
            .unwrap()
            .len(),
        1
    );

    let hl_states_fresh: Vec<HighlightSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&winner),
            "sync_get_highlight_states",
            &json!({ "highlightIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    dispatch(
        Arc::clone(&winner),
        "remove_highlight",
        &json!({
            "id": hl_id,
            "expectedDeleteToken": hl_states_fresh[0].delete_state_token,
        })
        .to_string(),
    )
    .await
    .unwrap();
    assert!(
        crate::commands::bookmarks::query_highlights(&winner.db, &book.id)
            .unwrap()
            .is_empty()
    );

    pair.shutdown();
}

// -----------------------------------------------------------------------------
// 13. Membership cascade deletions prune sole-surviving books & collections
//     in BOTH directions (ordinary delete & delete_survived_entity), offline
//     and after restart
// -----------------------------------------------------------------------------

#[tokio::test]
async fn membership_cascades_prune_sole_surviving_books_and_collections_offline_and_after_restart() {
    let (pair, b1) = PairedLibraries::new_with_book("Mem Book 1", false).await;

    let import_extra = |name: &str, title: &str| {
        let core_a = Arc::clone(&pair.core_a);
        let dir = pair._tmp.path().to_path_buf();
        let name = name.to_string();
        let title = title.to_string();
        async move {
            let (src, _) = write_source_epub(&dir, &name, &title);
            let b: Book = serde_json::from_value(
                dispatch(core_a, "import_book", &json!({ "filePath": src }).to_string())
                    .await
                    .unwrap(),
            )
            .unwrap();
            b
        }
    };
    let b2 = import_extra("mem2.epub", "Mem Book 2").await;
    let b3 = import_extra("mem3.epub", "Mem Book 3").await;
    let b4 = import_extra("mem4.epub", "Mem Book 4").await;

    let make_col = |name: &str| {
        let core_a = Arc::clone(&pair.core_a);
        let name = name.to_string();
        async move {
            let v = dispatch(
                core_a,
                "create_collection",
                &json!({ "name": name }).to_string(),
            )
            .await
            .unwrap();
            v["id"].as_str().unwrap().to_string()
        }
    };
    let c1 = make_col("Col 1").await;
    let c2 = make_col("Col 2").await;
    let c3 = make_col("Col 3").await;
    let c4 = make_col("Col 4").await;
    // Two-phase blob confirmation: confirm & publish book blobs on A, then pull all on B.
    pair.exchange_a_then_b().await;
    pair.exchange_b_then_a().await;

    // Case 1 (ordinary delete_collection -> prunes surviving book b1):
    // Mac A deletes b1; Mac B concurrently adds b1 to c1 (c1 itself is NOT deleted).
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": b1.id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "add_book_to_collection",
        &json!({ "collectionId": c1, "bookId": b1.id }).to_string(),
    )
    .await
    .unwrap();

    // Case 2 (ordinary delete_book -> prunes surviving collection c2):
    // Mac A deletes c2; Mac B concurrently adds b2 to c2 (b2 itself is NOT deleted).
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_collection",
        &json!({ "id": c2 }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "add_book_to_collection",
        &json!({ "collectionId": c2, "bookId": b2.id }).to_string(),
    )
    .await
    .unwrap();

    // Case 3 (delete_survived_entity("book", b3) -> prunes surviving collection c3):
    // Mac A deletes BOTH b3 and c3; Mac B concurrently adds b3 to c3 so BOTH survive solely via membership.
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": b3.id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_collection",
        &json!({ "id": c3 }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "add_book_to_collection",
        &json!({ "collectionId": c3, "bookId": b3.id }).to_string(),
    )
    .await
    .unwrap();

    // Case 4 (delete_survived_entity("collection", c4) -> prunes surviving book b4 + file):
    // Mac A deletes BOTH b4 and c4; Mac B concurrently adds b4 to c4 so BOTH survive solely via membership.
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_book",
        &json!({ "id": b4.id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_a),
        "delete_collection",
        &json!({ "id": c4 }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "add_book_to_collection",
        &json!({ "collectionId": c4, "bookId": b4.id }).to_string(),
    )
    .await
    .unwrap();

    pair.exchange_a_then_b().await;

    let b1_abs = pair
        .core_b
        .db
        .resolve_path(&query_book(&pair.core_b.db, &b1.id).unwrap().file_path);
    let b4_abs = pair
        .core_b
        .db
        .resolve_path(&query_book(&pair.core_b.db, &b4.id).unwrap().file_path);
    assert!(b1_abs.exists());
    assert!(b4_abs.exists());

    // Disconnect Mac B so all cases run completely offline!
    dispatch(Arc::clone(&pair.core_b), "library_sync_disconnect", "{}")
        .await
        .unwrap();

    // Case 1: Collection actions (remove_book_from_collection AND delete_collection)
    // MUST refuse with sync_error:book_survival_review_required when membership is the
    // sole reason book b1 survived — rolling back rows, sync history, dirty revisions,
    // local counter, and keeping b1's bytes untouched!
    let b1_bytes_before = fs::read(&b1_abs).unwrap();
    let replica_before_case1 = load_replica_state(&pair.core_b.db).unwrap();
    let dirty_before_case1 = list_dirty_revisions(&pair.core_b.db).unwrap();
    let counter_before_case1 = load_local_state(&pair.core_b.db).unwrap().counter;

    let rm_mem_err = dispatch(
        Arc::clone(&pair.core_b),
        "remove_book_from_collection",
        &json!({ "collectionId": c1, "bookId": b1.id }).to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(rm_mem_err.to_string(), "sync_error:book_survival_review_required");

    let del_col_err = dispatch(
        Arc::clone(&pair.core_b),
        "delete_collection",
        &json!({ "id": c1 }).to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(del_col_err.to_string(), "sync_error:book_survival_review_required");

    // Verify full atomic rollback of rows, history, dirty revisions, counter, and bytes!
    assert!(query_book(&pair.core_b.db, &b1.id).is_ok());
    assert_eq!(fs::read(&b1_abs).unwrap(), b1_bytes_before);
    assert!(crate::commands::collections::query_collections(&pair.core_b.db)
        .unwrap()
        .iter()
        .any(|c| c.id == c1));
    assert_eq!(
        crate::commands::collections::query_book_collections(&pair.core_b.db, &b1.id).unwrap(),
        vec![c1.clone()]
    );
    assert_eq!(load_replica_state(&pair.core_b.db).unwrap(), replica_before_case1);
    assert_eq!(list_dirty_revisions(&pair.core_b.db).unwrap(), dirty_before_case1);
    assert_eq!(load_local_state(&pair.core_b.db).unwrap().counter, counter_before_case1);

    // After explicit Keep on b1, retrying delete_collection(c1) succeeds, preserves b1 + bytes,
    // and agrees with M2 projection offline!
    let b1_surv: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "book", "entityIds": [b1.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let keep_b1: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_keep_entity",
            &json!({
                "entityKind": "book",
                "entityId": b1.id,
                "shownDeletionTokens": b1_surv[0].deletion_version_tokens,
                "expectedStateToken": b1_surv[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(keep_b1.status, "kept");

    dispatch(
        Arc::clone(&pair.core_b),
        "delete_collection",
        &json!({ "id": c1 }).to_string(),
    )
    .await
    .unwrap();
    assert!(query_book(&pair.core_b.db, &b1.id).is_ok());
    assert_eq!(fs::read(&b1_abs).unwrap(), b1_bytes_before);
    assert!(
        !crate::commands::collections::query_collections(&pair.core_b.db)
            .unwrap()
            .iter()
            .any(|c| c.id == c1)
    );

    // Execute Case 2: ordinary delete_book(b2) must prune c2 (safe direction: user deleted book).
    dispatch(
        Arc::clone(&pair.core_b),
        "delete_book",
        &json!({ "id": b2.id }).to_string(),
    )
    .await
    .unwrap();
    assert!(
        !crate::commands::collections::query_collections(&pair.core_b.db)
            .unwrap()
            .iter()
            .any(|c| c.id == c2),
        "c2 surviving solely via b2 membership must be pruned on delete_book"
    );

    // Execute Case 3: delete_survived_entity("book", b3) must prune c3.
    let b3_surv: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "book", "entityIds": [b3.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let del_b3: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_delete_survived_entity",
            &json!({
                "entityKind": "book",
                "entityId": b3.id,
                "expectedStateToken": b3_surv[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(del_b3.status, "deleted");
    assert!(
        !crate::commands::collections::query_collections(&pair.core_b.db)
            .unwrap()
            .iter()
            .any(|c| c.id == c3),
        "c3 surviving solely via b3 membership must be pruned on delete_survived_entity(book)"
    );

    // Execute Case 4: delete_survived_entity("collection", c4) MUST ALSO refuse with
    // sync_error:book_survival_review_required (preserving b4, c4, history, and bytes),
    // then after Keep book b4 -> retry delete_survived_entity("collection", c4) succeeds!
    let c4_surv: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "collection", "entityIds": [c4] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let b4_bytes_before = fs::read(&b4_abs).unwrap();
    let replica_before_case4 = load_replica_state(&pair.core_b.db).unwrap();
    let counter_before_case4 = load_local_state(&pair.core_b.db).unwrap().counter;

    let del_c4_err = dispatch(
        Arc::clone(&pair.core_b),
        "sync_delete_survived_entity",
        &json!({
            "entityKind": "collection",
            "entityId": c4,
            "expectedStateToken": c4_surv[0].state_token,
        })
        .to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(del_c4_err.to_string(), "sync_error:book_survival_review_required");
    assert!(query_book(&pair.core_b.db, &b4.id).is_ok());
    assert_eq!(fs::read(&b4_abs).unwrap(), b4_bytes_before);
    assert_eq!(load_replica_state(&pair.core_b.db).unwrap(), replica_before_case4);
    assert_eq!(load_local_state(&pair.core_b.db).unwrap().counter, counter_before_case4);

    // Keep book b4 first, then retry delete_survived_entity("collection", c4)!
    let b4_surv: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "book", "entityIds": [b4.id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let keep_b4: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_keep_entity",
            &json!({
                "entityKind": "book",
                "entityId": b4.id,
                "shownDeletionTokens": b4_surv[0].deletion_version_tokens,
                "expectedStateToken": b4_surv[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(keep_b4.status, "kept");

    let c4_surv_after_keep: Vec<EntitySurvivalView> = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_get_entity_survivals",
            &json!({ "entityKind": "collection", "entityIds": [c4] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let del_c4: EntitySurvivalActionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_delete_survived_entity",
            &json!({
                "entityKind": "collection",
                "entityId": c4,
                "expectedStateToken": c4_surv_after_keep[0].state_token,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(del_c4.status, "deleted");
    assert!(query_book(&pair.core_b.db, &b4.id).is_ok());
    assert_eq!(fs::read(&b4_abs).unwrap(), b4_bytes_before);

    // Verify M2 projection matches SQLite immediately AND after restart!
    // b1 and b4 were explicitly Kept (alive with intact bytes); b2, b3, and c1..c4 are deleted.
    let proj_before = load_replica_state(&pair.core_b.db).unwrap().project();
    assert!(proj_before.books.contains_key(&b1.id));
    assert!(proj_before.books.contains_key(&b4.id));
    assert!(!proj_before.books.contains_key(&b2.id));
    assert!(!proj_before.books.contains_key(&b3.id));
    for cid in [&c1, &c2, &c3, &c4] {
        assert!(!proj_before.collections.contains_key(cid));
    }

    let writer_b_before = load_local_state(&pair.core_b.db).unwrap().writer_id;
    let mac_b_dir = pair._tmp.path().join("mac-b");
    let _tmp_keep = pair.shutdown_keep_tmp();
    let (_host_b2, core_b2) = boot_disposable_core(&mac_b_dir);
    assert_eq!(
        load_local_state(&core_b2.db).unwrap().writer_id,
        writer_b_before,
        "restart must reopen the exact same SQLite database"
    );
    let proj_after = load_replica_state(&core_b2.db).unwrap().project();
    assert!(proj_after.books.contains_key(&b1.id));
    assert!(proj_after.books.contains_key(&b4.id));
    assert!(!proj_after.books.contains_key(&b2.id));
    assert!(!proj_after.books.contains_key(&b3.id));
    assert!(proj_after.collections.is_empty());
    assert!(
        crate::commands::collections::query_collections(&core_b2.db)
            .unwrap()
            .is_empty()
    );
    assert!(query_book(&core_b2.db, &b1.id).is_ok());
    assert!(query_book(&core_b2.db, &b4.id).is_ok());
    assert!(query_book(&core_b2.db, &b2.id).is_err());
    assert!(query_book(&core_b2.db, &b3.id).is_err());
    assert_eq!(fs::read(&b1_abs).unwrap(), b1_bytes_before);
    assert_eq!(fs::read(&b4_abs).unwrap(), b4_bytes_before);
    core_b2.shutdown();
}

#[tokio::test]
async fn m5c_ios_pdf_page_locators_round_trip_with_no_initial_echo_and_preserved_raw_identity() {
    let (pair, _seed_book) = PairedLibraries::new_with_book("Seed Book", false).await;

    // Create a minimal valid PDF on disk and import it into synthetic phone library (core_a).
    let pdf_path = pair._tmp.path().join("corpus-05-interop.pdf");
    {
        use lopdf::content::{Content, Operation};
        use lopdf::{Document, Object, Stream, dictionary};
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
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![10.into(), 20.into()]),
                Operation::new("Tj", vec![Object::string_literal("Phone passage")]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(&pdf_path).unwrap();
    }

    let book_a = crate::commands::books::import_book(
        &pair.core_a,
        pdf_path.to_string_lossy().into_owned(),
    )
    .unwrap();
    assert_eq!(book_a.format, "pdf");
    let phone_page = "pdf:page:12";
    let phone_highlight = "pdf:page:12:10.0,20.0,100.0,20.0";

    crate::commands::books::do_update_reading_progress(&book_a.id, 48, Some(phone_page), &pair.core_a.db)
        .unwrap();
    let hl_phone = crate::commands::bookmarks::do_add_highlight(
        &book_a.id,
        phone_highlight,
        Some("yellow"),
        Some("Phone note"),
        Some("Phone passage"),
        &pair.core_a.db,
    )
    .unwrap();
    let bm_phone = crate::commands::bookmarks::do_add_bookmark(
        &book_a.id,
        phone_page,
        Some("Page 12"),
        &pair.core_a.db,
    )
    .unwrap();

    pair.exchange_a_then_b().await;

    // Mac library (core_b) receives the exact raw iOS locators and IDs.
    let book_b = query_book(&pair.core_b.db, &book_a.id).unwrap();
    assert_eq!(book_b.current_cfi.as_deref(), Some(phone_page));
    assert_eq!(book_b.progress, 48);
    assert!(list_dirty_revisions(&pair.core_b.db).unwrap().is_empty());

    let hls_b = crate::commands::bookmarks::query_highlights(&pair.core_b.db, &book_a.id).unwrap();
    assert_eq!(hls_b.len(), 1);
    assert_eq!(hls_b[0].id, hl_phone.id);
    assert_eq!(hls_b[0].cfi_range, phone_highlight);

    let bms_b = crate::commands::bookmarks::query_bookmarks(&pair.core_b.db, &book_a.id).unwrap();
    assert_eq!(bms_b.len(), 1);
    assert_eq!(bms_b[0].id, bm_phone.id);
    assert_eq!(bms_b[0].cfi, phone_page);

    // Open on Mac, receive PdfViewer's initial-layout callback (`pdf:v1:p12`, initialLayout=true),
    // close, reopen, and receive initial-layout again -> ZERO new revision!
    let open1: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book_a.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open1.opened);
    let sid1 = open1.session_id.clone().unwrap();
    assert_eq!(
        open1.position.as_ref().and_then(|p| p.locator.as_deref()),
        Some(phone_page)
    );
    dispatch(
        Arc::clone(&pair.core_b),
        "update_reading_progress",
        &json!({
            "id": book_a.id,
            "progress": 46,
            "cfi": "pdf:v1:p12",
            "initialLayout": true,
            "sessionId": sid1,
        })
        .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "sync_close_reading_session",
        &json!({ "sessionId": sid1 }).to_string(),
    )
    .await
    .unwrap();

    // Reopen and emit initial layout again -> still zero dirty revisions and raw locator intact.
    let open2: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&pair.core_b),
            "sync_open_reading_session",
            &json!({ "bookId": book_a.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid2 = open2.session_id.clone().unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "update_reading_progress",
        &json!({
            "id": book_a.id,
            "progress": 46,
            "cfi": "pdf:v1:p12",
            "initialLayout": true,
            "sessionId": sid2,
        })
        .to_string(),
    )
    .await
    .unwrap();

    assert!(list_dirty_revisions(&pair.core_b.db).unwrap().is_empty());
    let book_b_after_reopen = query_book(&pair.core_b.db, &book_a.id).unwrap();
    assert_eq!(book_b_after_reopen.current_cfi.as_deref(), Some(phone_page));
    assert_eq!(book_b_after_reopen.progress, 48);
    let rs_b = load_replica_state(&pair.core_b.db)
        .unwrap()
        .reading_states
        .get(&book_a.id)
        .unwrap()
        .clone();
    assert_eq!(rs_b.position.candidates().len(), 1);
    assert_eq!(
        rs_b.position.candidates()[0].value.locator.as_deref(),
        Some(phone_page)
    );

    // Recoloring the phone highlight on Mac preserves its ID and raw pdf:page:* locator.
    dispatch(
        Arc::clone(&pair.core_b),
        "update_highlight_color",
        &json!({ "id": hl_phone.id, "color": "green" }).to_string(),
    )
    .await
    .unwrap();

    // A deliberate Mac page turn writes normal desktop pdf:v1:p13 cleanly without creating a conflict.
    dispatch(
        Arc::clone(&pair.core_b),
        "update_reading_progress",
        &json!({
            "id": book_a.id,
            "progress": 52,
            "cfi": "pdf:v1:p13",
            "initialLayout": false,
            "sessionId": sid2,
        })
        .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&pair.core_b),
        "sync_close_reading_session",
        &json!({ "sessionId": sid2 }).to_string(),
    )
    .await
    .unwrap();

    pair.exchange_b_then_a().await;

    let book_a_final = query_book(&pair.core_a.db, &book_a.id).unwrap();
    assert_eq!(book_a_final.current_cfi.as_deref(), Some("pdf:v1:p13"));
    assert_eq!(book_a_final.progress, 52);
    let hls_a_final = crate::commands::bookmarks::query_highlights(&pair.core_a.db, &book_a.id).unwrap();
    assert_eq!(hls_a_final.len(), 1);
    assert_eq!(hls_a_final[0].id, hl_phone.id);
    assert_eq!(hls_a_final[0].cfi_range, phone_highlight);
    assert_eq!(hls_a_final[0].color, "green");

    pair.shutdown();
}
