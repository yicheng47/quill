//! Local integration and Swift/Rust fixture interoperability regressions for
//! #370 M6 (`icloud-ready`). The 359-synthetic-book production benchmark and
//! retained-storage / superseded-generation measurements extend the existing
//! M4b benchmark in `sync::icloud::tests`.
//!
//! All tests use disposable `TempDir` homes, isolated SQLite databases,
//! `is_dev = true`, and simulated or opt-in synthetic local backends. Zero
//! real Apple iCloud APIs, real accounts, or installed user data are touched.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::handler::server::wrapper::Parameters;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::json;
use tempfile::TempDir;

use crate::commands::{self, bookmarks, books};
use crate::db::Db;
use crate::dispatch::dispatch;
use crate::error::AppResult;
use crate::host::{boot, BootConfig, Core, ShellHost};
use crate::mcp::server::QuillMcpHandler;
use crate::mcp::state::McpState;
use crate::mcp::tools::collections::CollectionBookArgs;
use crate::mcp::tools::library::AddBookArgs;
use crate::sync::capture::{capture_initial_library, list_dirty_revisions, load_replica_state};
use crate::sync::controller::{
    CheckIcloudResult, ConfirmSyncResult, LibrarySyncStatusSnapshot, MAC_REAL_ICLOUD_QUALIFIED,
};
use crate::sync::device::DeviceIdentity;
use crate::sync::format::{
    reconstruct_writer_generation, verify_blob_bytes, LibraryId, ObjectKey, ProtectionMode,
    Sha256Digest, FORMAT_VERSION, PROVIDER_MANAGED_DISCLOSURE_ID,
};
use crate::sync::icloud::simulated_backend::{
    SharedSimulatedIcloudContainer, SimulatedAccountToken,
};
use crate::sync::icloud::{
    bind_icloud_destination, IcloudConsent, IcloudProvider, IcloudProviderConfig,
    IcloudTransferErrorKind,
};
use crate::sync::identity::{load_local_state, CaptureState};
use crate::sync::merge::{ReplicaProjection, ReplicaState, WriterId};
use crate::sync::publish::{load_active_destination, PublicationRuntimeMode};
use crate::sync::reader_state::{HighlightSyncStateView, OpenReadingSessionResult};
use crate::sync::reconcile::{reconcile, ReconcileOptions, ReconcileTrigger};
use crate::sync::recovery::{
    decode_migration_baseline, discover_and_verify_remote_baselines, RemoteBaselineDiscovery,
};
use crate::sync::worker::{FlushOutcome, SyncWorkerConfig, SyncWorkerStatus};

#[derive(Default)]
struct RecordingHost {
    events: Mutex<Vec<(String, serde_json::Value)>>,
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

fn fast_worker_config() -> SyncWorkerConfig {
    SyncWorkerConfig {
        local_edit_debounce: Duration::from_millis(30),
        local_edit_max_delay: Duration::from_millis(120),
        periodic_interval: Duration::from_secs(60),
        shutdown_timeout: Duration::from_secs(3),
        run_launch_pass: false,
    }
}

fn boot_disposable_core(base: &Path) -> (Arc<RecordingHost>, Arc<Core>) {
    let appdata = base.join("appdata");
    let logs = base.join("logs");
    fs::create_dir_all(&appdata).unwrap();
    fs::create_dir_all(&logs).unwrap();
    let host = Arc::new(RecordingHost::default());
    let cfg = BootConfig {
        app_data_base_dir: appdata,
        log_dir: logs,
        is_dev: true,
        mcp_binary_path: base.join("quill-mcp"),
        pdfium_path: None,
        dict_path: None,
        expected_identity: None,
    };
    let core = boot(cfg, Arc::clone(&host) as Arc<dyn ShellHost>).unwrap();
    (host, core)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    pred()
}

fn make_valid_png_bytes(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    bytes.extend_from_slice(&[
        0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, r, g, b, r ^ g, g ^ b, 0x01, 0x02,
    ]);
    bytes
}

fn make_valid_epub_bytes(title: &str, author: &str, with_cover: bool) -> Vec<u8> {
    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let cover_meta = if with_cover {
        r#"<meta name="cover" content="cover-img"/>"#
    } else {
        ""
    };
    let cover_item = if with_cover {
        r#"<item id="cover-img" href="cover.png" media-type="image/png"/>"#
    } else {
        ""
    };
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="uid">urn:uuid:m6-{title}</dc:identifier>
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
    {cover_meta}
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    {cover_item}
  </manifest>
  <spine toc="ncx"><itemref idref="ch1"/></spine>
</package>"#
    );
    let ch1 = format!(
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><section id=\"cafe\u{0301}\"><p>{title} chapter body text.</p></section></body></html>"
    );
    let ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap><navPoint id="n1" playOrder="1"><navLabel><text>Chapter 1</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap>
</ncx>"#;
    let png_1x1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let mut buf = Vec::new();
    {
        let cursor = std::io::Cursor::new(&mut buf);
        let mut zip = zip::ZipWriter::new(cursor);
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let deflated = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(container_xml).unwrap();
        zip.start_file("OEBPS/content.opf", deflated).unwrap();
        zip.write_all(opf.as_bytes()).unwrap();
        zip.start_file("OEBPS/ch1.xhtml", deflated).unwrap();
        zip.write_all(ch1.as_bytes()).unwrap();
        zip.start_file("OEBPS/toc.ncx", deflated).unwrap();
        zip.write_all(ncx).unwrap();
        if with_cover {
            zip.start_file("OEBPS/cover.png", stored).unwrap();
            zip.write_all(png_1x1).unwrap();
        }
        zip.finish().unwrap();
    }
    buf
}

fn make_valid_pdf_bytes(label: &str, page_count: u32) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    assert!(page_count >= 1);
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
    let mut kids: Vec<Object> = Vec::with_capacity(page_count as usize);
    for page_num in 1..=page_count {
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![10.into(), 20.into()]),
                Operation::new("Tj", vec![Object::string_literal(format!("{label} page {page_num}"))]),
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
        kids.push(page_id.into());
    }
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => kids,
        "Count" => i64::from(page_count),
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

fn assert_flush_completed(outcome: FlushOutcome, label: &str) -> SyncWorkerStatus {
    match outcome {
        FlushOutcome::Completed(status) => status,
        other => panic!("{label}: expected FlushOutcome::Completed, got {other:?}"),
    }
}

async fn dispatch_sync_settled(
    core: Arc<Core>,
    cmd: &str,
    args_json: &str,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match dispatch(Arc::clone(&core), cmd, args_json).await {
            Ok(v) => return v,
            Err(e)
                if e.to_string().contains("operation_in_progress")
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("{cmd} failed: {e}"),
        }
    }
}

async fn sync_now_settled(core: Arc<Core>) -> LibrarySyncStatusSnapshot {
    serde_json::from_value(dispatch_sync_settled(core, "library_sync_sync_now", "{}").await)
        .unwrap()
}

/// Flush and confirm every staged generation for `core` against a manual-confirm
/// simulated container until both `sync_dirty_revisions` and unconfirmed
/// `sync_staged_objects` are completely drained (preventing partial background
/// worker bursts from leaving later edits staged unconfirmed).
fn publish_and_confirm_all(core: &Arc<Core>, container: &SharedSimulatedIcloudContainer) {
    for _ in 0..8 {
        let _ = assert_flush_completed(
            core.sync_worker.flush_now(Duration::from_secs(10), false),
            "publish_and_confirm_all pre-confirm flush",
        );
        container.confirm_all_staged_uploads();
        let _ = assert_flush_completed(
            core.sync_worker.flush_now(Duration::from_secs(10), false),
            "publish_and_confirm_all post-confirm flush",
        );
        let dirty_empty = list_dirty_revisions(&core.db).unwrap().is_empty();
        let unconfirmed: i64 = core
            .db
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM sync_staged_objects WHERE upload_state != 'confirmed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if dirty_empty && unconfirmed == 0 {
            return;
        }
    }
    let dirty_len = list_dirty_revisions(&core.db).unwrap().len();
    let unconfirmed: i64 = core
        .db
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM sync_staged_objects WHERE upload_state != 'confirmed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    panic!(
        "publish_and_confirm_all did not drain (dirty={dirty_len}, unconfirmed_staged={unconfirmed})"
    );
}

/// Poll `library_sync_get_status` while the synthetic observer's background
/// pass is transiently in `"syncing"` until it settles on `expected`.
#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
async fn wait_settled_status(core: Arc<Core>, expected: &str) -> LibrarySyncStatusSnapshot {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        if st.state == expected {
            return st;
        }
        if st.state != "syncing" || Instant::now() >= deadline {
            assert_eq!(
                st.state, expected,
                "status did not settle to {expected} (error_code={:?})",
                st.error_code
            );
            return st;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Assert directly on raw UTF-8 JSON bytes (before serde parses into a sorted
/// `BTreeMap`) that every JSON object at every nesting depth has keys in strictly
/// ascending UTF-8 byte order (matching `sync::format::tests`).
fn assert_canonical_sorted_keys(bytes: &[u8]) {
    fn skip_ws(b: &[u8], pos: &mut usize) {
        while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        }
    }
    fn parse_str(b: &[u8], src: &str, pos: &mut usize) -> String {
        let start = *pos;
        assert_eq!(b[*pos], b'"');
        *pos += 1;
        while *pos < b.len() {
            match b[*pos] {
                b'\\' => *pos += 2,
                b'"' => {
                    *pos += 1;
                    return serde_json::from_str(&src[start..*pos]).unwrap();
                }
                _ => *pos += 1,
            }
        }
        panic!("unterminated JSON string");
    }
    fn check(b: &[u8], src: &str, pos: &mut usize) {
        skip_ws(b, pos);
        match b[*pos] {
            b'{' => {
                *pos += 1;
                skip_ws(b, pos);
                if b[*pos] == b'}' {
                    *pos += 1;
                    return;
                }
                let mut prev: Option<String> = None;
                loop {
                    skip_ws(b, pos);
                    let key = parse_str(b, src, pos);
                    if let Some(ref p) = prev {
                        assert!(
                            p.as_bytes() < key.as_bytes(),
                            "raw JSON object keys not strictly sorted ascending: {p:?} >= {key:?}"
                        );
                    }
                    prev = Some(key);
                    skip_ws(b, pos);
                    assert_eq!(b[*pos], b':');
                    *pos += 1;
                    check(b, src, pos);
                    skip_ws(b, pos);
                    if b[*pos] == b',' {
                        *pos += 1;
                    } else {
                        assert_eq!(b[*pos], b'}');
                        *pos += 1;
                        return;
                    }
                }
            }
            b'[' => {
                *pos += 1;
                skip_ws(b, pos);
                if b[*pos] == b']' {
                    *pos += 1;
                    return;
                }
                loop {
                    check(b, src, pos);
                    skip_ws(b, pos);
                    if b[*pos] == b',' {
                        *pos += 1;
                    } else {
                        assert_eq!(b[*pos], b']');
                        *pos += 1;
                        return;
                    }
                }
            }
            b'"' => {
                let _ = parse_str(b, src, pos);
            }
            _ => {
                while *pos < b.len()
                    && !matches!(b[*pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                {
                    *pos += 1;
                }
            }
        }
    }
    let src = std::str::from_utf8(bytes).expect("JSON payload must be valid UTF-8");
    let mut pos = 0usize;
    check(src.as_bytes(), src, &mut pos);
    skip_ws(src.as_bytes(), &mut pos);
    assert_eq!(pos, src.len());
}

#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
fn copy_dir_recursive(src: &Path, dst: &Path) {
    if !src.exists() {
        return;
    }
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else if src_path.is_file() {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

// =============================================================================
// 1. Normal build: populated schema-014 upgrade, identity preservation, offline
//    use, zero outbox on a never-linked library, zero provider traffic, no UI
// =============================================================================

#[tokio::test]
async fn m6_normal_build_v14_upgrade_offline_zero_outbox_and_no_provider_traffic() {
    const {
        assert!(
            !MAC_REAL_ICLOUD_QUALIFIED,
            "real Apple iCloud activation must stay locked off"
        );
    }

    let tmp = TempDir::new().unwrap();
    let appdata = tmp.path().join("appdata");
    let local_dir = crate::paths::resolve_data_dir_from_base(&appdata, true);
    fs::create_dir_all(local_dir.join("books")).unwrap();
    fs::create_dir_all(local_dir.join("covers")).unwrap();

    // Pre-existing device identity and legacy marker must survive upgrade verbatim.
    let device_before = DeviceIdentity::load_or_create(&local_dir).unwrap();
    fs::write(local_dir.join(".icloud_setting"), r#"{"enabled":true}"#).unwrap();

    let epub_bytes = make_valid_epub_bytes("Frankenstein", "Mary Shelley", true);
    let pdf_bytes = make_valid_pdf_bytes("Constitution excerpt", 1);
    fs::write(local_dir.join("books/b1.epub"), &epub_bytes).unwrap();
    fs::write(local_dir.join("books/b2.pdf"), &pdf_bytes).unwrap();
    let cover_bytes = make_valid_png_bytes(10, 20, 30);

    // Seed a populated schema-014 database including legacy sync tables.
    {
        let conn = Connection::open(local_dir.join("quill.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=OFF;")
            .unwrap();
        Db::run_migrations_up_to(&conn, 14).unwrap();
        let ts = 1_700_000_000_000i64;
        conn.execute(
            "INSERT INTO books (id, title, author, description, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
             VALUES ('b1', 'Frankenstein', 'Mary Shelley', 'Classic', 'books/b1.epub', 'epub', 'Gothic', 220, 'reading', 35, 'epubcfi(/6/8)', ?1, ?1, 'legacy-mac', ?2)",
            params![ts, cover_bytes.as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO books (id, title, author, description, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
             VALUES ('b2', 'US Constitution', 'Founders', NULL, 'books/b2.pdf', 'pdf', 'Law', 85, 'unread', 0, NULL, ?1, ?1, 'legacy-mac', NULL)",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('h1', 'b1', 'epubcfi(/6/8!/2)', 'yellow', 'Existing note', 'Passage', ?1, ?1, 'legacy-mac')",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _replay_state (peer_device, last_event_id, last_snapshot_id, updated_at)
             VALUES ('legacy-peer', 'ev-1', 'snap-1', ?1)",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _tombstones (entity, id, ts) VALUES ('book', 'old-deleted', ?1)",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _pending_publish (id, ts, body_json, created_at)
             VALUES ('pp-1', ?1, '{\"kind\":\"legacy\"}', ?1)",
            params![ts],
        )
        .unwrap();
    }

    // In default builds (without `sync-local-test-backend`), even placing a valid
    // synthetic sibling harness MUST be ignored with zero audit traffic and no UI!
    let decoy_harness_dir = appdata.join("com.wycstudios.quill-dev-sync-harness");
    #[cfg(not(feature = "sync-local-test-backend"))]
    {
        fs::create_dir_all(decoy_harness_dir.join("container/Documents")).unwrap();
        fs::write(
            decoy_harness_dir.join("harness.json"),
            r#"{"marker":"quill-m5b-synthetic-icloud-v1","accountId":"decoy","autoConfirmUploads":true}"#,
        )
        .unwrap();
    }

    // First boot through real `quill_core::boot` upgrades schema 14 -> 18.
    let (_host1, core1) = boot_disposable_core(tmp.path());
    assert_eq!(core1.db.schema_version(), 18);
    assert_eq!(core1.device, device_before);
    assert!(!core1.sync_worker.is_active());

    let status1: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core1), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!status1.controls_enabled);
    assert_eq!(status1.state, "disabled");
    assert!(!status1.recovery.needs_attention);
    assert!(status1.connected_library.is_none());

    // Every sync command fails closed with zero provider traffic.
    for (cmd, args) in [
        ("library_sync_check_icloud", "{}"),
        ("library_sync_preview", r#"{"scenario":"empty_destination"}"#),
        ("library_sync_preview", r#"{"scenario":"fresh_start_from_mac"}"#),
        ("library_sync_sync_now", "{}"),
        ("library_sync_disconnect", "{}"),
        ("library_sync_preview_legacy_reset", "{}"),
        (
            "library_sync_confirm_legacy_reset",
            r#"{"resetHandle":"reset-1"}"#,
        ),
        ("library_sync_dismiss_legacy_reset", "{}"),
    ] {
        let err = dispatch(Arc::clone(&core1), cmd, args)
            .await
            .expect_err("sync command must stay locked on normal build");
        assert!(
            err.to_string().contains("sync_error:pending_qualification")
                || err.to_string().contains("sync_error:unsupported_platform"),
            "unexpected error for {cmd}: {err}"
        );
    }

    // Exercise offline use across every domain on the never-linked library.
    dispatch(
        Arc::clone(&core1),
        "update_book_metadata",
        &json!({ "id": "b1", "title": "Frankenstein (1818)", "author": "Mary Shelley" })
            .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core1),
        "update_reading_progress",
        &json!({ "id": "b1", "progress": 52, "cfi": "epubcfi(/6/12!/4)", "initialLayout": false })
            .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core1),
        "update_book_pages",
        &json!({ "id": "b2", "pages": 85 }).to_string(),
    )
    .await
    .unwrap();
    let hl_new = dispatch(
        Arc::clone(&core1),
        "add_highlight",
        &json!({
            "bookId": "b2",
            "cfiRange": "pdf:v1:p12;r=12:10,20,110,40",
            "color": "blue",
            "note": "Offline PDF note",
            "textContent": "Article I"
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_new_id = hl_new["id"].as_str().unwrap().to_string();
    dispatch(
        Arc::clone(&core1),
        "add_bookmark",
        &json!({ "bookId": "b2", "cfi": "pdf:v1:p12", "label": "Page 12" }).to_string(),
    )
    .await
    .unwrap();
    let vw = dispatch(
        Arc::clone(&core1),
        "add_vocab_word",
        &json!({
            "bookId": "b1",
            "word": "galvanism",
            "definition": "electric contraction",
            "contextSentence": "Experiments in galvanism.",
            "cfi": "epubcfi(/6/12!/4)"
        })
        .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core1),
        "update_vocab_mastery",
        &json!({ "id": vw["id"].as_str().unwrap(), "mastery": "learning" }).to_string(),
    )
    .await
    .unwrap();
    let col = dispatch(
        Arc::clone(&core1),
        "create_collection",
        &json!({ "name": "Offline Shelf" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core1),
        "add_book_to_collection",
        &json!({ "collectionId": col["id"].as_str().unwrap(), "bookId": "b1" }).to_string(),
    )
    .await
    .unwrap();
    let chat = dispatch(
        Arc::clone(&core1),
        "create_chat",
        &json!({ "bookId": "b1", "title": "Offline Chat" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core1),
        "save_chat_message",
        &json!({ "chatId": chat["id"].as_str().unwrap(), "role": "user", "content": "Hello" })
            .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core1),
        "remove_highlight",
        &json!({ "id": hl_new_id }).to_string(),
    )
    .await
    .unwrap();

    core1.shutdown();

    // Restart Core and prove data, identity, legacy tables, zero outbox, and zero provider traffic.
    let (_host2, core2) = boot_disposable_core(tmp.path());
    assert_eq!(core2.device, device_before);
    assert_eq!(DeviceIdentity::load_or_create(&local_dir).unwrap(), device_before);
    assert_eq!(load_local_state(&core2.db).unwrap().capture_state, CaptureState::Inactive);
    assert_eq!(load_local_state(&core2.db).unwrap().counter, 0);
    assert!(
        list_dirty_revisions(&core2.db).unwrap().is_empty(),
        "never-linked library must leave zero sync outbox revisions"
    );
    assert!(load_replica_state(&core2.db).unwrap().books.is_empty());

    let b1 = commands::books::get_book(&core2, "b1".to_string()).unwrap();
    assert_eq!(b1.title, "Frankenstein (1818)");
    assert_eq!(b1.progress, 52);
    assert_eq!(b1.current_cfi.as_deref(), Some("epubcfi(/6/12!/4)"));
    assert_eq!(fs::read(core2.local_dir.join("books/b1.epub")).unwrap(), epub_bytes);
    assert_eq!(fs::read(core2.local_dir.join("books/b2.pdf")).unwrap(), pdf_bytes);

    {
        let conn = core2.db.reader();
        let counts: (i64, i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM sync_destinations),
                    (SELECT COUNT(*) FROM sync_staged_generations),
                    (SELECT COUNT(*) FROM sync_download_queue),
                    (SELECT COUNT(*) FROM _replay_state),
                    (SELECT COUNT(*) FROM _tombstones),
                    (SELECT COUNT(*) FROM _pending_publish)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(counts, (0, 0, 0, 1, 1, 1));
    }

    assert!(
        !decoy_harness_dir.join("audit.jsonl").exists(),
        "normal build must never write provider audit traffic"
    );
    core2.shutdown();
}

// =============================================================================
// 2. Two-database integrated QuillCore path: discovery, consent, create/join,
//    all supported edit domains including standalone MCP, two-way restart,
//    repair, stale decisions, expired handles, faults, idle no-op & isolation
// =============================================================================

#[tokio::test]
async fn m6_two_databases_full_domain_mcp_restart_repair_faults_and_isolation() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("mac-a");
    let dir_b = tmp.path().join("mac-b");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud")).unwrap();
    let backend_a = container.device_backend(Some(SimulatedAccountToken::new("acct-m6", 1)));
    let backend_b = container.device_backend(Some(SimulatedAccountToken::new("acct-m6", 2)));

    let epub_bytes = make_valid_epub_bytes("Frankenstein", "Mary Shelley", true);
    let pdf_bytes = make_valid_pdf_bytes("US Constitution text", 15);
    let mcp_epub_bytes = make_valid_epub_bytes("MCP Imported Book", "MCP Author", true);
    let src_epub = tmp.path().join("frankenstein.epub");
    let src_pdf = tmp.path().join("constitution.pdf");
    let src_mcp = tmp.path().join("mcp-book.epub");
    fs::write(&src_epub, &epub_bytes).unwrap();
    fs::write(&src_pdf, &pdf_bytes).unwrap();
    fs::write(&src_mcp, &mcp_epub_bytes).unwrap();

    let (host_a, core_a) = boot_disposable_core(&dir_a);
    let (_host_b, core_b) = boot_disposable_core(&dir_b);
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    // Import EPUB and PDF into A.
    let epub_book: books::Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_epub.to_string_lossy() }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let pdf_book: books::Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_pdf.to_string_lossy() }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        pdf_book.pages,
        Some(15),
        "test PDF must have 15 real pages so p12 and p13 are in-range"
    );

    // 1. Explicit discovery, expired handle eviction, and unchecked consent rejection.
    let check_a: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(check_a.outcome, "preview_ready");
    let first_handle = check_a.preview.as_ref().unwrap().preview_handle.clone();

    // Cancel first preview -> exact `invalid_preview_handle` with zero writes.
    dispatch(
        Arc::clone(&core_a),
        "library_sync_cancel_preview",
        &json!({ "previewHandle": first_handle }).to_string(),
    )
    .await
    .unwrap();
    let cancelled_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_confirm",
        &json!({
            "previewHandle": first_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("cancelled preview handle must fail closed");
    assert_eq!(cancelled_err.to_string(), "sync_error:invalid_preview_handle");
    assert!(!container.container_root().join("Documents/v2").exists());

    // Genuine handle expiry via MAX_CACHED_HANDLES (8) eviction -> oldest handle fails with `invalid_preview_handle`.
    let evicted_handle = serde_json::from_value::<CheckIcloudResult>(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap()
    .preview
    .unwrap()
    .preview_handle;
    for _ in 0..8 {
        let _: CheckIcloudResult = serde_json::from_value(
            dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
    }
    let evicted_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_confirm",
        &json!({
            "previewHandle": evicted_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("evicted preview handle must fail closed");
    assert_eq!(evicted_err.to_string(), "sync_error:invalid_preview_handle");
    assert!(!container.container_root().join("Documents/v2").exists());

    // Fresh preview -> missing disclosure rejected with exact `disclosure_not_acknowledged`.
    let check_a2: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let handle_a = check_a2.preview.unwrap().preview_handle;
    let no_consent_err = dispatch(
        Arc::clone(&core_a),
        "library_sync_confirm",
        &json!({ "previewHandle": handle_a }).to_string(),
    )
    .await
    .expect_err("confirm without disclosure acknowledgement must fail closed");
    assert_eq!(
        no_consent_err.to_string(),
        "sync_error:disclosure_not_acknowledged"
    );
    assert!(!container.container_root().join("Documents/v2").exists());

    // Obtain a fresh preview handle after rejected confirm and commit with disclosure.
    let check_a3: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let handle_a3 = check_a3.preview.unwrap().preview_handle;
    let conf_a: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "library_sync_confirm",
            &json!({
                "previewHandle": handle_a3,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conf_a.phase, "publishing");

    // Delayed provider acknowledgement: staged locally -> pending > 0, verified sync time still None.
    let st_delayed: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st_delayed.connected_library.as_ref().unwrap().pending_uploads > 0);
    assert!(
        st_delayed
            .connected_library
            .as_ref()
            .unwrap()
            .last_verified_sync_at
            .is_none()
    );

    // Confirm uploads -> finalize and attach worker.
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    container.confirm_all_staged_uploads();
    let _ = assert_flush_completed(core_a.sync_worker.flush_now(Duration::from_secs(5), false), "line 949");
    let st_a_ok: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_a_ok.state, "up_to_date");
    let verified_t0 = st_a_ok
        .connected_library
        .as_ref()
        .unwrap()
        .last_verified_sync_at
        .expect("verified sync time recorded after confirmation");

    // 2. Peer B explicitly discovers and joins the existing library.
    let check_b: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    assert_eq!(check_b.outcome, "preview_ready");
    let prev_b = check_b.preview.unwrap();
    assert_eq!(prev_b.scenario, "join_existing_v2");
    assert_eq!(prev_b.counts.to_download, 2);
    let _: ConfirmSyncResult = serde_json::from_value(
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
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    container.confirm_all_staged_uploads();
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(5), false), "line 991");
    assert_eq!(
        commands::books::get_book(&core_b, epub_book.id.clone())
            .unwrap()
            .title,
        epub_book.title
    );
    assert_eq!(
        commands::books::get_book(&core_b, pdf_book.id.clone())
            .unwrap()
            .title,
        pdf_book.title
    );

    // 3. Exercise ALL supported edit domains on A & B (metadata, reading state,
    //    highlights/competing notes/stale resolution, bookmarks, vocab reviews,
    //    collections + membership, chats + ordered messages, and standalone MCP).
    // Metadata & Finished/Unread semantics on A.
    dispatch(
        Arc::clone(&core_a),
        "update_book_metadata",
        &json!({ "id": epub_book.id, "title": "Frankenstein — M6", "author": "M. Shelley" })
            .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "update_reading_progress",
        &json!({ "id": epub_book.id, "progress": 42, "cfi": "epubcfi(/6/8!/4/2)", "initialLayout": false })
            .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "mark_finished",
        &json!({ "id": epub_book.id }).to_string(),
    )
    .await
    .unwrap();

    // Local edit alone MUST NOT advance `last_verified_sync_at` before cloud confirmation!
    let _ = assert_flush_completed(core_a.sync_worker.flush_now(Duration::from_secs(5), false), "line 1034");
    let st_unconfirmed_edit: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st_unconfirmed_edit.connected_library.as_ref().unwrap().pending_uploads > 0);
    assert_eq!(
        st_unconfirmed_edit
            .connected_library
            .as_ref()
            .unwrap()
            .last_verified_sync_at,
        Some(verified_t0),
        "local edit alone must never advance last_verified_sync_at"
    );

    // Highlight, bookmark, vocab, collections, and chat seeded on A (valid 2-comma EPUB3 CFI range).
    let hl_val = dispatch(
        Arc::clone(&core_a),
        "add_highlight",
        &json!({
            "bookId": epub_book.id,
            "cfiRange": "epubcfi(/6/8!/4/2/2,/1:0,/1:16)",
            "color": "yellow",
            "note": "Initial note",
            "textContent": "Frankenstein passage"
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_id = hl_val["id"].as_str().unwrap().to_string();

    let hl_to_delete_val = dispatch(
        Arc::clone(&core_a),
        "add_highlight",
        &json!({
            "bookId": pdf_book.id,
            "cfiRange": "pdf:v1:p1;r=1:10,20,100,40",
            "color": "yellow",
            "note": "Will be deleted",
            "textContent": "Delete me"
        })
        .to_string(),
    )
    .await
    .unwrap();
    let hl_to_delete_id = hl_to_delete_val["id"].as_str().unwrap().to_string();

    let bm_val = dispatch(
        Arc::clone(&core_a),
        "add_bookmark",
        &json!({ "bookId": pdf_book.id, "cfi": "pdf:v1:p1", "label": "PDF Start" }).to_string(),
    )
    .await
    .unwrap();
    let bm_id = bm_val["id"].as_str().unwrap().to_string();

    let vw_val = dispatch(
        Arc::clone(&core_a),
        "add_vocab_word",
        &json!({
            "bookId": epub_book.id,
            "word": "prometheus",
            "definition": "forethought",
            "contextSentence": "The modern Prometheus.",
            "cfi": "epubcfi(/6/8!/4/2)"
        })
        .to_string(),
    )
    .await
    .unwrap();
    let vw_id = vw_val["id"].as_str().unwrap().to_string();

    let col1: serde_json::Value = dispatch(
        Arc::clone(&core_a),
        "create_collection",
        &json!({ "name": "Classics" }).to_string(),
    )
    .await
    .unwrap();
    let col2: serde_json::Value = dispatch(
        Arc::clone(&core_a),
        "create_collection",
        &json!({ "name": "Reference" }).to_string(),
    )
    .await
    .unwrap();
    let col1_id = col1["id"].as_str().unwrap().to_string();
    let col2_id = col2["id"].as_str().unwrap().to_string();
    dispatch(
        Arc::clone(&core_a),
        "reorder_collections",
        &json!({ "ids": [col2_id, col1_id] }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "add_book_to_collection",
        &json!({ "collectionId": col1_id, "bookId": epub_book.id }).to_string(),
    )
    .await
    .unwrap();

    let chat_val = dispatch(
        Arc::clone(&core_a),
        "create_chat",
        &json!({ "bookId": epub_book.id, "title": "Discussion" }).to_string(),
    )
    .await
    .unwrap();
    let chat_id = chat_val["id"].as_str().unwrap().to_string();
    dispatch(
        Arc::clone(&core_a),
        "save_chat_message",
        &json!({ "chatId": chat_id, "role": "user", "content": "Prompt from A" }).to_string(),
    )
    .await
    .unwrap();

    // Sync A -> B (confirming the earlier staged unconfirmed edit PLUS the new domain
    // records cleanly) so both peers hold the complete shared baseline before concurrent edits.
    publish_and_confirm_all(&core_a, &container);
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(10), false), "line 1160");

    // Verify Finished=100% preserved locator on B.
    let b_epub = commands::books::get_book(&core_b, epub_book.id.clone()).unwrap();
    assert_eq!(b_epub.status, "finished");
    assert_eq!(b_epub.progress, 100);
    assert_eq!(b_epub.current_cfi.as_deref(), Some("epubcfi(/6/8!/4/2)"));

    // Concurrent edits on A and B while disconnected from each other's uploads:
    // - A edits highlight note to "Note from A", reviews vocab once, sends chat reply, deletes hl_to_delete.
    // - B edits highlight note to "Note from B" AND color to "green", reviews vocab once, renames collection, sends chat message.
    dispatch(
        Arc::clone(&core_a),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Note from A" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "update_vocab_mastery",
        &json!({ "id": vw_id, "mastery": "learning" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "remove_highlight",
        &json!({ "id": hl_to_delete_id }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_a),
        "save_chat_message",
        &json!({ "chatId": chat_id, "role": "assistant", "content": "Reply from A" }).to_string(),
    )
    .await
    .unwrap();

    dispatch(
        Arc::clone(&core_b),
        "update_highlight_note",
        &json!({ "id": hl_id, "note": "Note from B" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "update_highlight_color",
        &json!({ "id": hl_id, "color": "green" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "update_vocab_mastery",
        &json!({ "id": vw_id, "mastery": "mastered" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "rename_collection",
        &json!({ "id": col1_id, "name": "Gothic Classics" }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "save_chat_message",
        &json!({ "chatId": chat_id, "role": "user", "content": "Follow-up from B" }).to_string(),
    )
    .await
    .unwrap();

    // In-process MCP handler writes on A over an independent second SQLite handle
    // (real `McpState` + `QuillMcpHandler` writing `.mcp-notify` observed by `core_a`'s
    // live `mcp::notify::spawn_watcher`; distinct from QA's external stdio `quill-mcp` MCP-02 check).
    let mcp_book_id = {
        let mcp_db_ro = Db::init(&core_a.local_dir).unwrap();
        let ro_handler =
            QuillMcpHandler::new(McpState::new(mcp_db_ro, false, Some(&core_a.local_dir)));
        let ro_err = ro_handler
            .add_book(Parameters(AddBookArgs {
                file_path: src_mcp.to_string_lossy().into_owned(),
            }))
            .await
            .expect_err("MCP add_book must fail when write_enabled=false");
        assert!(ro_err.message.contains("Write access was not enabled"));

        dispatch(
            Arc::clone(&core_a),
            "set_setting",
            &json!({ "key": "mcp_write_enabled", "value": "true" }).to_string(),
        )
        .await
        .unwrap();

        let mcp_db_rw = Db::init(&core_a.local_dir).unwrap();
        let rw_handler =
            QuillMcpHandler::new(McpState::new(mcp_db_rw, true, Some(&core_a.local_dir)));
        let add_res = rw_handler
            .add_book(Parameters(AddBookArgs {
                file_path: src_mcp.to_string_lossy().into_owned(),
            }))
            .await
            .unwrap();
        assert_eq!(add_res.is_error, Some(false));
        let add_text = match &add_res.content[0].raw {
            rmcp::model::RawContent::Text(t) => &t.text,
            other => panic!("expected MCP text result, got {other:?}"),
        };
        let add_json: serde_json::Value = serde_json::from_str(add_text).unwrap();
        let book_id = add_json["id"].as_str().unwrap().to_string();

        let notify_books = fs::read_to_string(core_a.local_dir.join(".mcp-notify")).unwrap();
        let notify_books_json: serde_json::Value = serde_json::from_str(&notify_books).unwrap();
        assert_eq!(notify_books_json["domain"], json!("books"));

        let col_res = rw_handler
            .add_book_to_collection(Parameters(CollectionBookArgs {
                collection_id: col2_id.clone(),
                book_id: book_id.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(col_res.is_error, Some(false));

        let notify_col = fs::read_to_string(core_a.local_dir.join(".mcp-notify")).unwrap();
        let notify_col_json: serde_json::Value = serde_json::from_str(&notify_col).unwrap();
        assert_eq!(notify_col_json["domain"], json!("collections"));

        assert!(
            wait_until(Duration::from_secs(5), || {
                let evs = host_a.events.lock().unwrap();
                evs.iter().any(|(ev, _)| {
                    ev == "mcp:books-changed" || ev == "mcp:collections-changed"
                })
            }),
            "live mcp::notify watcher must emit shell refresh event and wake SyncWorker"
        );
        book_id
    };

    // Exchange both directions (A <-> B) and confirm.
    publish_and_confirm_all(&core_a, &container);
    publish_and_confirm_all(&core_b, &container);
    let _ = assert_flush_completed(
        core_a.sync_worker.flush_now(Duration::from_secs(10), false),
        "A receive after MCP exchange",
    );
    let _ = assert_flush_completed(
        core_b.sync_worker.flush_now(Duration::from_secs(10), false),
        "B receive after MCP exchange",
    );

    // Verify competing highlight notes retained AND stale resolution token rejected!
    let hl_states_b: Vec<HighlightSyncStateView> = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_get_highlight_states",
            &json!({ "highlightIds": [hl_id] }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let conflicted = hl_states_b.iter().find(|h| h.highlight_id == hl_id).unwrap();
    assert!(conflicted.has_note_conflict);
    assert_eq!(conflicted.color.as_deref(), Some("green"));
    assert_eq!(conflicted.note_variants.len(), 2);

    // Submitting a stale decision covering only one of the two variants fails closed as "stale"!
    let stale_res = dispatch(
        Arc::clone(&core_b),
        "sync_resolve_highlight_note",
        &json!({
            "highlightId": hl_id,
            "note": "Stale merge",
            "shownVersionTokens": conflicted.note_variants[0].version_tokens,
            "expectedStateToken": conflicted.note_state_token,
        })
        .to_string(),
    )
    .await
    .unwrap();
    assert_eq!(stale_res["status"], json!("stale"));

    // Keep the unresolved competing-note conflict AND the deleted-highlight tombstone
    // intact across restart to prove retained conflict and deletion history parity!
    // Verify additive vocab review count == 2 and MCP book arrived on B!
    let b_vocab: i64 = core_b
        .db
        .reader()
        .query_row(
            "SELECT review_count FROM vocab_words WHERE id = ?1",
            params![vw_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(b_vocab, 2, "concurrent vocab reviews must accumulate additively");
    assert_eq!(
        commands::books::get_book(&core_b, mcp_book_id.clone())
            .unwrap()
            .title,
        "MCP Imported Book"
    );
    let mcp_book_in_col2_on_b: i64 = core_b
        .db
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM collection_books WHERE collection_id = ?1 AND book_id = ?2",
            params![col2_id, mcp_book_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        mcp_book_in_col2_on_b, 1,
        "MCP add_book_to_collection membership must converge to peer B"
    );

    // 4. Incomplete listing guard: must NOT falsely delete, mark verified complete,
    //    or advance last_verified_sync_at.
    let st_b_before_inc: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let last_verified_before_inc = st_b_before_inc
        .connected_library
        .as_ref()
        .unwrap()
        .last_verified_sync_at;
    backend_b.set_listing_complete(false);
    let ws_inc = assert_flush_completed(
        core_b.sync_worker.flush_now(Duration::from_secs(10), false),
        "incomplete listing pass",
    );
    assert!(!ws_inc.verified_complete, "incomplete listing must leave verified_complete=false");
    assert_eq!(
        ws_inc.last_error_code.as_deref(),
        Some("incomplete_discovery")
    );
    let st_b_inc: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_b_inc
            .connected_library
            .as_ref()
            .unwrap()
            .last_verified_sync_at,
        last_verified_before_inc,
        "incomplete listing must not advance last_verified_sync_at"
    );
    assert!(commands::books::get_book(&core_b, epub_book.id.clone()).is_ok());

    backend_b.set_listing_complete(true);
    let ws_recovered = assert_flush_completed(
        core_b.sync_worker.flush_now(Duration::from_secs(10), false),
        "listing-complete recovery pass",
    );
    assert!(ws_recovered.verified_complete);
    assert!(ws_recovered.last_error_code.is_none());

    // 5. Redelivery & repeated idle cycles MUST NOT upload anywhere in the container
    //    (counted directly via `set_coord_write_hook`, plus verified completed passes & unchanged counter).
    let counter_a_before = load_local_state(&core_a.db).unwrap().counter;
    let counter_b_before = load_local_state(&core_b.db).unwrap().counter;
    let idle_writes_a = Arc::new(AtomicUsize::new(0));
    let idle_writes_b = Arc::new(AtomicUsize::new(0));
    {
        let wa = Arc::clone(&idle_writes_a);
        backend_a.set_coord_write_hook(Some(Arc::new(move |_| {
            wa.fetch_add(1, Ordering::SeqCst);
            None
        })));
        let wb = Arc::clone(&idle_writes_b);
        backend_b.set_coord_write_hook(Some(Arc::new(move |_| {
            wb.fetch_add(1, Ordering::SeqCst);
            None
        })));
    }
    for cycle in 0..3 {
        backend_a.fire_remote_change();
        backend_b.fire_remote_change();
        let ws_a = assert_flush_completed(
            core_a.sync_worker.flush_now(Duration::from_secs(10), false),
            &format!("idle cycle {cycle} A"),
        );
        let ws_b = assert_flush_completed(
            core_b.sync_worker.flush_now(Duration::from_secs(10), false),
            &format!("idle cycle {cycle} B"),
        );
        assert!(ws_a.verified_complete);
        assert!(ws_b.verified_complete);
    }
    backend_a.set_coord_write_hook(None);
    backend_b.set_coord_write_hook(None);
    assert_eq!(
        idle_writes_a.load(Ordering::SeqCst),
        0,
        "idle/redelivery cycles on A must trigger zero coordinated writes anywhere"
    );
    assert_eq!(
        idle_writes_b.load(Ordering::SeqCst),
        0,
        "idle/redelivery cycles on B must trigger zero coordinated writes anywhere"
    );
    assert_eq!(load_local_state(&core_a.db).unwrap().counter, counter_a_before);
    assert_eq!(load_local_state(&core_b.db).unwrap().counter, counter_b_before);

    // 6. Repair: remove local EPUB file AND clear cover_data on B -> repair restores exact bytes!
    let epub_b_rel = commands::books::get_book(&core_b, epub_book.id.clone())
        .unwrap()
        .file_path;
    let epub_b_abs = core_b.local_dir.join(&epub_b_rel);
    let expected_epub_sha = Sha256Digest::from_bytes(&fs::read(&epub_b_abs).unwrap());
    let expected_cover_sha = {
        let cov: Vec<u8> = core_b
            .db
            .reader()
            .query_row(
                "SELECT cover_data FROM books WHERE id = ?1",
                params![epub_book.id],
                |r| r.get(0),
            )
            .unwrap();
        Sha256Digest::from_bytes(&cov)
    };
    fs::remove_file(&epub_b_abs).unwrap();
    {
        let conn = core_b.db.conn.lock().unwrap();
        conn.execute(
            "UPDATE books SET cover_data = NULL WHERE id = ?1",
            params![epub_book.id],
        )
        .unwrap();
    }
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(5), true), "line 1505");
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(&epub_b_abs).unwrap()),
        expected_epub_sha,
        "repair must restore exact missing EPUB bytes"
    );
    let repaired_cover: Vec<u8> = core_b
        .db
        .reader()
        .query_row(
            "SELECT cover_data FROM books WHERE id = ?1",
            params![epub_book.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        Sha256Digest::from_bytes(&repaired_cover),
        expected_cover_sha,
        "repair must restore exact missing cover_data bytes"
    );
    assert_eq!(
        load_local_state(&core_b.db).unwrap().counter,
        counter_b_before,
        "repair must not mint local edits"
    );

    // 7. Two-way restart: shut down BOTH A and B, reboot fresh Cores, and compare
    //    bytes, projections, pending counts, and retained conflict + deletion history!
    core_a.shutdown();
    core_b.shutdown();

    let (_host_a2, core_a2) = boot_disposable_core(&dir_a);
    let (_host_b2, core_b2) = boot_disposable_core(&dir_b);
    core_a2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_b2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let st_a2 = sync_now_settled(Arc::clone(&core_a2)).await;
    let st_b2 = sync_now_settled(Arc::clone(&core_b2)).await;
    assert_eq!(st_a2.state, "up_to_date");
    assert_eq!(st_b2.state, "up_to_date");
    assert_eq!(st_a2.connected_library.as_ref().unwrap().pending_uploads, 0);
    assert_eq!(st_a2.connected_library.as_ref().unwrap().pending_downloads, 0);
    assert_eq!(st_b2.connected_library.as_ref().unwrap().pending_uploads, 0);
    assert_eq!(st_b2.connected_library.as_ref().unwrap().pending_downloads, 0);
    assert!(list_dirty_revisions(&core_a2.db).unwrap().is_empty());
    assert!(list_dirty_revisions(&core_b2.db).unwrap().is_empty());

    // Exact ReplicaState parity (including competing note variants & deletion markers!).
    let state_a = load_replica_state(&core_a2.db).unwrap();
    let state_b = load_replica_state(&core_b2.db).unwrap();
    assert_eq!(state_a, state_b, "restarted peer ReplicaStates must match identically");
    assert_eq!(
        state_a.project(),
        state_b.project(),
        "restarted peer projections must match identically"
    );
    assert_eq!(state_a.highlights[&hl_id].note.candidates.len(), 2);
    assert!(state_a.highlights.contains_key(&hl_to_delete_id));
    assert!(
        !state_a.project().highlights.contains_key(&hl_to_delete_id),
        "deleted highlight must remain suppressed while tombstone history is retained"
    );
    assert_eq!(
        commands::bookmarks::list_bookmarks(&core_b2, pdf_book.id.clone())
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect::<Vec<_>>(),
        vec![bm_id]
    );
    assert_eq!(
        commands::chats::list_chat_messages(&core_a2, chat_id.clone())
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        commands::chats::list_chat_messages(&core_b2, chat_id.clone())
            .unwrap()
            .len(),
        3
    );

    // Byte-for-byte parity on all 3 synced book files and covers across both restarted peers.
    for bid in [&epub_book.id, &pdf_book.id, &mcp_book_id] {
        let ba = commands::books::get_book(&core_a2, bid.clone()).unwrap();
        let bb = commands::books::get_book(&core_b2, bid.clone()).unwrap();
        assert_eq!(
            Sha256Digest::from_bytes(&fs::read(core_a2.local_dir.join(&ba.file_path)).unwrap()),
            Sha256Digest::from_bytes(&fs::read(core_b2.local_dir.join(&bb.file_path)).unwrap()),
            "book file bytes mismatch for {bid}"
        );
        let cov_a: Option<Vec<u8>> = core_a2
            .db
            .reader()
            .query_row("SELECT cover_data FROM books WHERE id = ?1", params![bid], |r| r.get(0))
            .unwrap();
        let cov_b: Option<Vec<u8>> = core_b2
            .db
            .reader()
            .query_row("SELECT cover_data FROM books WHERE id = ?1", params![bid], |r| r.get(0))
            .unwrap();
        assert_eq!(cov_a, cov_b, "cover_data bytes mismatch for {bid}");
    }

    // 8. Offline, pause/reconfirm, and cross-account isolation (same library_id on Account B).
    dispatch(
        Arc::clone(&core_b2),
        "update_reading_progress",
        &json!({ "id": pdf_book.id, "progress": 15, "cfi": "pdf:v1:p3", "initialLayout": false })
            .to_string(),
    )
    .await
    .unwrap();
    let _ = assert_flush_completed(core_b2.sync_worker.flush_now(Duration::from_secs(5), false), "line 1629");
    let staged_keys: Vec<String> = {
        let conn = core_b2.db.reader();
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
    assert!(!staged_keys.is_empty());
    for k in &staged_keys {
        let parsed = ObjectKey::parse(k).unwrap();
        container.set_upload_error(&parsed, IcloudTransferErrorKind::Offline, "offline");
    }
    let _ = assert_flush_completed(core_b2.sync_worker.flush_now(Duration::from_secs(5), true), "line 1647");
    let st_off: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_off.state, "paused_offline");
    for k in &staged_keys {
        let parsed = ObjectKey::parse(k).unwrap();
        container.clear_upload_error(&parsed);
    }
    container.confirm_all_staged_uploads();
    let st_resumed: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b2), "library_sync_retry", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_resumed.state, "up_to_date");

    // Disconnect B, swap to a different Apple Account exposing the SAME library_id ->
    // MUST refuse with exact `cross_destination_history_blocked` and ZERO coordinated writes!
    let _ = dispatch(Arc::clone(&core_b2), "library_sync_disconnect", "{}")
        .await
        .unwrap();
    backend_b.set_account(Some(SimulatedAccountToken::new("acct-foreign", 99)));
    let foreign_writes = Arc::new(AtomicUsize::new(0));
    {
        let fw = Arc::clone(&foreign_writes);
        backend_b.set_coord_write_hook(Some(Arc::new(move |_| {
            fw.fetch_add(1, Ordering::SeqCst);
            None
        })));
    }
    let check_foreign: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b2), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let foreign_prev = check_foreign
        .preview
        .expect("foreign preview surfaces isolation blocker");
    assert!(
        !foreign_prev.can_commit,
        "foreign account with retained local history must be blocked even with matching library_id"
    );
    let foreign_confirm_err = dispatch(
        Arc::clone(&core_b2),
        "library_sync_confirm",
        &json!({
            "previewHandle": foreign_prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("foreign confirm must fail closed");
    assert_eq!(
        foreign_confirm_err.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    backend_b.set_coord_write_hook(None);
    assert_eq!(
        foreign_writes.load(Ordering::SeqCst),
        0,
        "blocked cross-account check and confirm must perform zero coordinated writes anywhere"
    );

    // Mint a fresh UNUSED preview handle right before shutdown so post-restart expiry is
    // genuinely independent of the consumed foreign confirm handle above.
    let check_before_restart: CheckIcloudResult = serde_json::from_value(
        dispatch(Arc::clone(&core_b2), "library_sync_check_icloud", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    let handle_before_restart = check_before_restart
        .preview
        .expect("fresh unused preview handle before restart")
        .preview_handle;
    core_b2.shutdown();
    let (_hb3, core_b3) = boot_disposable_core(&dir_b);
    core_b3
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    let post_restart_err = dispatch(
        Arc::clone(&core_b3),
        "library_sync_confirm",
        &json!({
            "previewHandle": handle_before_restart,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("preview handle from prior process must be expired after restart");
    assert_eq!(
        post_restart_err.to_string(),
        "sync_error:invalid_preview_handle"
    );

    core_a2.shutdown();
    core_b3.shutdown();
}

// =============================================================================
// 3. Separate synthetic build (`--features sync-local-test-backend`):
//    two independent dev profiles exercising real `SyntheticQaIcloudBackend`
//    with `harness.json` and `audit.jsonl` verification
// =============================================================================

#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
#[tokio::test]
async fn m6_synthetic_build_two_databases_discovery_consent_faults_and_isolation() {
    use crate::sync::test_harness::{
        SYNTHETIC_HARNESS_AUDIT_FILE, SYNTHETIC_HARNESS_CONFIG_FILE,
        SYNTHETIC_HARNESS_CONTAINER_DIR, SYNTHETIC_HARNESS_DIR_NAME, SYNTHETIC_HARNESS_MARKER,
    };

    let tmp = TempDir::new().unwrap();
    let profile_a = tmp.path().join("profile-a");
    let profile_b = tmp.path().join("profile-b");
    let harness_a = profile_a.join("appdata").join(SYNTHETIC_HARNESS_DIR_NAME);
    let harness_b = profile_b.join("appdata").join(SYNTHETIC_HARNESS_DIR_NAME);
    let docs_a = harness_a
        .join(SYNTHETIC_HARNESS_CONTAINER_DIR)
        .join("Documents");
    let docs_b = harness_b
        .join(SYNTHETIC_HARNESS_CONTAINER_DIR)
        .join("Documents");
    fs::create_dir_all(&docs_a).unwrap();
    fs::create_dir_all(&docs_b).unwrap();

    // Atomic sibling-temp + rename write so the 250ms polling observer never reads truncated JSON.
    let write_cfg = |harness_dir: &Path, cfg: serde_json::Value| {
        let cfg_path = harness_dir.join(SYNTHETIC_HARNESS_CONFIG_FILE);
        let tmp_path = harness_dir.join(format!("{SYNTHETIC_HARNESS_CONFIG_FILE}.tmp"));
        fs::write(&tmp_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        fs::rename(&tmp_path, &cfg_path).unwrap();
    };

    write_cfg(
        &harness_a,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": false,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );

    let epub_bytes = make_valid_epub_bytes("Synthetic Round Trip", "Author S", true);
    let src_epub = tmp.path().join("synth.epub");
    fs::write(&src_epub, &epub_bytes).unwrap();

    // Boot A -> zero audit entries before explicit Check iCloud.
    let (_ha, core_a) = boot_disposable_core(&profile_a);
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let book_a: books::Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_epub.to_string_lossy() }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let st_cold: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st_cold.controls_enabled);
    assert_eq!(st_cold.state, "off");
    assert!(!harness_a.join(SYNTHETIC_HARNESS_AUDIT_FILE).exists());

    // Explicit read-only Check iCloud -> zero coordinate_write in audit.jsonl.
    let check_a: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_a), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let audit_ro = fs::read_to_string(harness_a.join(SYNTHETIC_HARNESS_AUDIT_FILE)).unwrap();
    assert!(audit_ro.contains("\"readOnlyConsent\":true"));
    assert!(!audit_ro.contains("\"op\":\"coordinate_write\""));

    // Confirm create with `autoConfirmUploads: false` -> stays pending across restart!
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
    let st_pend: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st_pend.connected_library.as_ref().unwrap().pending_uploads > 0);
    assert!(st_pend.connected_library.as_ref().unwrap().last_verified_sync_at.is_none());
    core_a.shutdown();

    // Restart A -> pending persists; enable autoConfirmUploads -> syncs to up_to_date!
    let (_ha2, core_a2) = boot_disposable_core(&profile_a);
    core_a2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let st_pend_restart: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_a2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        st_pend_restart
            .connected_library
            .as_ref()
            .unwrap()
            .pending_uploads
            > 0
    );
    write_cfg(
        &harness_a,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );
    let _ = sync_now_settled(Arc::clone(&core_a2)).await;
    let st_ok = wait_settled_status(Arc::clone(&core_a2), "up_to_date").await;
    assert_eq!(st_ok.state, "up_to_date");

    // Copy A's synthetic container to B and join on B.
    copy_dir_recursive(&docs_a, &docs_b);
    let (_hb, core_b) = boot_disposable_core(&profile_b);
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let check_b: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let prev_b = check_b.preview.unwrap();
    assert_eq!(prev_b.scenario, "join_existing_v2");
    assert_eq!(prev_b.counts.to_download, 1);
    let _: ConfirmSyncResult = serde_json::from_value(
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
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    let st_b = wait_settled_status(Arc::clone(&core_b), "up_to_date").await;
    assert_eq!(st_b.state, "up_to_date");
    let got_b = commands::books::get_book(&core_b, book_a.id.clone()).unwrap();
    assert_eq!(fs::read(core_b.local_dir.join(&got_b.file_path)).unwrap(), epub_bytes);

    // Faults on synthetic harness: incomplete listing, quota, offline, and foreign account isolation!
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": false
        }),
    );
    let ws_synth_inc = assert_flush_completed(
        core_b.sync_worker.flush_now(Duration::from_secs(10), false),
        "synthetic incomplete listing pass",
    );
    assert!(!ws_synth_inc.verified_complete);
    assert_eq!(
        ws_synth_inc.last_error_code.as_deref(),
        Some("incomplete_discovery")
    );
    assert!(commands::books::get_book(&core_b, book_a.id.clone()).is_ok());

    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": false,
            "quotaExceeded": true
        }),
    );
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({ "id": book_a.id, "progress": 25, "cfi": "epubcfi(/6/4!)", "initialLayout": false })
            .to_string(),
    )
    .await
    .unwrap();
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(10), false), "line 1969");
    let st_quota = wait_settled_status(Arc::clone(&core_b), "paused_quota").await;
    assert_eq!(st_quota.state, "paused_quota");

    // Offline pause via synthetic config -> recovers on Retry when back online!
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": false,
            "offline": true
        }),
    );
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(10), true), "line 1983");
    let st_off = wait_settled_status(Arc::clone(&core_b), "paused_offline").await;
    assert_eq!(st_off.state, "paused_offline");

    // Sign-out pause -> explicit same-account resume reconfirm!
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": null,
            "autoConfirmUploads": true
        }),
    );
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(10), true), "line 1996");
    let st_signed_out = wait_settled_status(Arc::clone(&core_b), "paused_account_mismatch").await;
    assert_eq!(st_signed_out.state, "paused_account_mismatch");

    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );
    let _ = dispatch_sync_settled(Arc::clone(&core_b), "library_sync_resume_same_account", "{}").await;
    let st_resumed = wait_settled_status(Arc::clone(&core_b), "up_to_date").await;
    assert_eq!(st_resumed.state, "up_to_date");

    // Low disk space pause on synthetic harness during local edit stage, then recover!
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": true,
            "availableDiskBytes": 1
        }),
    );
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({ "id": book_a.id, "progress": 30, "cfi": "epubcfi(/6/6!)", "initialLayout": false })
            .to_string(),
    )
    .await
    .unwrap();
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(10), false), "line 2032");
    let st_low = wait_settled_status(Arc::clone(&core_b), "paused_low_space").await;
    assert_eq!(st_low.state, "paused_low_space");
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-a",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );
    let _ = dispatch_sync_settled(Arc::clone(&core_b), "library_sync_retry", "{}").await;
    let st_low_rec = wait_settled_status(Arc::clone(&core_b), "up_to_date").await;
    assert_eq!(st_low_rec.state, "up_to_date");

    // Disconnect and switch to foreign account B -> blocked with zero writes to foreign account!
    let _ = dispatch_sync_settled(Arc::clone(&core_b), "library_sync_disconnect", "{}").await;
    let _ = fs::remove_file(harness_b.join(SYNTHETIC_HARNESS_AUDIT_FILE));
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-acct-foreign",
            "autoConfirmUploads": true
        }),
    );
    let check_foreign: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let foreign_prev = check_foreign.preview.unwrap();
    assert!(!foreign_prev.can_commit);
    let foreign_confirm_err = dispatch(
        Arc::clone(&core_b),
        "library_sync_confirm",
        &json!({
            "previewHandle": foreign_prev.preview_handle,
            "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
        })
        .to_string(),
    )
    .await
    .expect_err("synthetic foreign confirm must fail closed");
    assert_eq!(
        foreign_confirm_err.to_string(),
        "sync_error:cross_destination_history_blocked"
    );
    let foreign_audit = fs::read_to_string(harness_b.join(SYNTHETIC_HARNESS_AUDIT_FILE)).unwrap();
    assert!(
        !foreign_audit.contains("\"op\":\"coordinate_write\""),
        "foreign account check & blocked confirm must record zero coordinate_write entries"
    );

    core_a2.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 4. Swift `v2_recovery_managed_swift` fixture (pinned verbatim from merged
//    yicheng47/quill-ios PR #49 `85d16c03b26701ccbe0a4e4df6ca0408ce508e7d`,
//    tree identical to `a7842700c1c1d85971eeb8ab4da58e7b745cef9f`, fixture tree
//    `8d6fe757cb27f8f7e44e176ca9b273be928b5826`):
//    actual Rust codec + baseline decode + IcloudProvider reconciliation parity
// =============================================================================

#[derive(Debug, Deserialize)]
struct SwiftRecoveryFixtureCase {
    schema_version: u32,
    case_id: String,
    format_version: u32,
    protection_mode: String,
    disclosure_id: String,
    library_id: String,
    baseline: SwiftRecoveryBaselineEntry,
    objects: Vec<SwiftRecoveryObjectEntry>,
    expected_baseline_state: ReplicaState,
    expected_merged_state: ReplicaState,
    expected_merged_projection: ReplicaProjection,
    forbidden_portable_substrings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SwiftRecoveryBaselineEntry {
    file: String,
    object_key: String,
    byte_length: u64,
    digest: String,
    baseline_writer_id: String,
    baseline_state_digest: String,
    source_coverage_digest: String,
}

#[derive(Debug, Deserialize)]
struct SwiftRecoveryObjectEntry {
    file: String,
    object_key: String,
    byte_length: u64,
    digest: String,
}

#[test]
fn m6_swift_v2_recovery_managed_fixture_codec_and_reconcile_parity() {
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/v2_recovery_managed_swift");
    let case_raw = fs::read_to_string(fixture_dir.join("case.json"))
        .expect("pinned v2_recovery_managed_swift/case.json must exist");
    let case: SwiftRecoveryFixtureCase = serde_json::from_str(&case_raw).unwrap();
    assert_eq!(case.schema_version, 1);
    assert_eq!(case.case_id, "swift_provider_managed_migration_baseline_01");
    assert_eq!(case.format_version, FORMAT_VERSION);
    assert_eq!(case.protection_mode, "provider_managed");
    assert_eq!(case.disclosure_id, PROVIDER_MANAGED_DISCLOSURE_ID);

    let library = LibraryId::parse(&case.library_id).unwrap();
    let objects_dir = fixture_dir.join("objects");

    // Verify exact file inventory on disk matches `case.objects`.
    let mut disk_files = BTreeSet::new();
    for entry in fs::read_dir(&objects_dir).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_file() {
            disk_files.insert(format!("objects/{}", entry.file_name().to_string_lossy()));
        }
    }
    let expected_files: BTreeSet<String> = case.objects.iter().map(|o| o.file.clone()).collect();
    assert_eq!(disk_files, expected_files);

    // Verify exact byte_length, SHA-256 digest, raw UTF-8 + raw sorted JSON keys,
    // and privacy exclusions across ALL 12 objects (including all 3 binary blobs!).
    let mut object_bytes: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
    for obj in &case.objects {
        let key = ObjectKey::parse(&obj.object_key).unwrap();
        let raw = fs::read(fixture_dir.join(&obj.file)).unwrap();
        assert_eq!(raw.len() as u64, obj.byte_length, "length mismatch for {}", obj.file);
        assert_eq!(
            Sha256Digest::from_bytes(&raw).as_prefixed_str(),
            obj.digest,
            "digest mismatch for {}",
            obj.file
        );
        for forbidden in &case.forbidden_portable_substrings {
            let needle = forbidden.as_bytes();
            assert!(
                !needle.is_empty() && !raw.windows(needle.len()).any(|w| w == needle),
                "Swift portable object {} leaked forbidden bytes {forbidden:?}",
                obj.file
            );
        }
        if !matches!(key, ObjectKey::Blob { .. }) {
            let _ = std::str::from_utf8(&raw).expect("Swift JSON must be valid UTF-8");
            assert_canonical_sorted_keys(&raw);
        }
        assert!(object_bytes.insert(key, raw).is_none());
    }

    // Decode Swift-emitted migration baseline using actual Rust `decode_migration_baseline`.
    assert_eq!(case.baseline.file, "objects/baseline.json");
    let baseline_key = ObjectKey::parse(&case.baseline.object_key).unwrap();
    let baseline_bytes = object_bytes.get(&baseline_key).unwrap();
    assert_eq!(baseline_bytes.len() as u64, case.baseline.byte_length);
    assert_eq!(
        Sha256Digest::from_bytes(baseline_bytes).as_prefixed_str(),
        case.baseline.digest
    );
    let decoded_baseline = decode_migration_baseline(
        &library,
        PublicationRuntimeMode::Production,
        &baseline_key,
        baseline_bytes,
    )
    .expect("Rust decoder must accept Swift provider_managed migration baseline");
    assert_eq!(
        decoded_baseline.parsed_protection_mode().unwrap(),
        ProtectionMode::ProviderManaged
    );
    assert_eq!(
        decoded_baseline.parsed_baseline_writer_id().unwrap().to_string(),
        case.baseline.baseline_writer_id
    );
    assert_eq!(
        decoded_baseline.parsed_baseline_state_digest().unwrap().as_prefixed_str(),
        case.baseline.baseline_state_digest
    );
    assert_eq!(
        decoded_baseline.source_coverage_digest,
        case.baseline.source_coverage_digest
    );
    let baseline_state = decoded_baseline.to_replica_state().unwrap();
    assert_eq!(
        baseline_state,
        case.expected_baseline_state,
        "decoded Swift baseline ReplicaState mismatch"
    );
    assert_eq!(
        decoded_baseline
            .tombstones
            .get("book")
            .and_then(|books| books.get("book-deleted"))
            .copied(),
        Some(12_000),
        "decoded Swift baseline must carry explicit book-deleted legacy tombstone"
    );

    // Reconstruct both Swift writers in `provider_managed` mode, verify blobs,
    // and check merge convergence in BOTH orders + idempotent replay.
    let writer_a = WriterId::parse("a1000000-0000-4000-8000-000000000001").unwrap();
    let writer_b = WriterId::parse("b2000000-0000-4000-8000-000000000002").unwrap();
    let mut states = Vec::new();
    for writer in [writer_a, writer_b] {
        let mkey = ObjectKey::manifest(library.clone(), writer, 1).unwrap();
        let mbytes = object_bytes.get(&mkey).unwrap();
        let rec = reconstruct_writer_generation(
            &library,
            Some(writer),
            &mkey,
            mbytes,
            |k| object_bytes.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(rec.manifest.protection_mode, ProtectionMode::ProviderManaged);
        for blob in &rec.manifest.blobs {
            let raw = object_bytes.get(&blob.object_key).unwrap();
            verify_blob_bytes(&library, blob, &blob.object_key, raw).unwrap();
        }
        states.push(rec.state);
    }

    let mut fwd = ReplicaState::new();
    for s in &states {
        fwd.merge_into(s).unwrap();
    }
    let mut rev = ReplicaState::new();
    for s in states.iter().rev() {
        rev.merge_into(s).unwrap();
    }
    for s in &states {
        rev.merge_into(s).unwrap();
    }
    assert_eq!(fwd, case.expected_merged_state);
    assert_eq!(rev, case.expected_merged_state);
    assert_eq!(fwd.project(), case.expected_merged_projection);

    // Reconcile the exact Swift objects into a real temporary SQLite library via `IcloudProvider`.
    let tmp = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud")).unwrap();
    for (key, raw) in &object_bytes {
        let dst = shared
            .container_root()
            .join("Documents")
            .join(key.as_str());
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, raw).unwrap();
        shared.confirm_upload(key);
    }

    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-swift-rec", 1)));
    let (_host, core) = boot_disposable_core(&tmp.path().join("desktop"));
    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let _ = capture_initial_library(&core.db).unwrap();
    let (token, bound, resolved) = bind_icloud_destination(
        &core.db,
        &core.secrets,
        backend.as_ref(),
        false,
        &consent,
        library.clone(),
    )
    .unwrap();
    let mut prov = IcloudProvider::new(
        Arc::clone(&backend),
        resolved,
        library.clone(),
        bound,
        tmp.path().join("stage"),
        IcloudProviderConfig::default(),
    )
    .unwrap();

    // Verify baseline compatibility against BOTH visible Swift writers directly via
    // `discover_and_verify_remote_baselines` (as specified in the fixture README).
    let visible_writers = BTreeSet::from([writer_a, writer_b]);
    let discovery = discover_and_verify_remote_baselines(
        &prov,
        &library,
        PublicationRuntimeMode::Production,
        &fwd,
        &visible_writers,
    )
    .expect("discover_and_verify_remote_baselines must succeed on Swift fixture");
    match discovery {
        RemoteBaselineDiscovery::SingleVerified { candidate } => {
            assert_eq!(
                candidate.baseline.parsed_baseline_writer_id().unwrap().to_string(),
                case.baseline.baseline_writer_id
            );
            assert_eq!(
                candidate
                    .baseline
                    .parsed_baseline_state_digest()
                    .unwrap()
                    .as_prefixed_str(),
                case.baseline.baseline_state_digest
            );
            assert_eq!(
                candidate.baseline.source_coverage_digest,
                case.baseline.source_coverage_digest
            );
            assert_eq!(
                candidate
                    .baseline
                    .tombstones
                    .get("book")
                    .and_then(|books| books.get("book-deleted"))
                    .copied(),
                Some(12_000),
                "verified remote baseline candidate must carry book-deleted tombstone"
            );
        }
        other => panic!("expected RemoteBaselineDiscovery::SingleVerified, got {other:?}"),
    }
    assert!(
        !fwd.books.contains_key("book-deleted"),
        "merged writer state must not resurrect tombstoned book-deleted"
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

    let dune = commands::books::get_book(&core, "book-dune".to_string()).unwrap();
    assert_eq!(dune.progress, 80);
    assert_eq!(dune.current_cfi.as_deref(), Some("epubcfi(/6/16!/4/2)"));
    let spec = commands::books::get_book(&core, "book-spec".to_string()).unwrap();
    assert_eq!(spec.progress, 50);
    assert!(spec.cover_data.is_none(), "book-spec intentionally carries cover_ref: null");
    assert!(
        commands::books::get_book(&core, "book-deleted".to_string()).is_err(),
        "tombstoned book-deleted must remain suppressed"
    );
    let dune_hls = commands::bookmarks::list_highlights(&core, "book-dune".to_string()).unwrap();
    let hl_ids: BTreeSet<String> = dune_hls.into_iter().map(|h| h.id).collect();
    assert_eq!(
        hl_ids,
        BTreeSet::from(["hl-shared-01".to_string(), "hl-offline-ios-b".to_string()])
    );

    core.shutdown();
}

// =============================================================================
// 5. Reader locator interop across BOTH peers after restart:
//    EPUB ranges, phone `pdf:page:12:10.0,20.0,100.0,20.0`, desktop
//    `pdf:v1:p12;r=12:10,20,110,40`, multi-page ranges, PDF bookmarks, recolor,
//    missing cover, resume without echo, final real page turn, & restart parity
// =============================================================================

#[tokio::test]
async fn m6_reader_locator_interop_epub_pdf_multipage_bookmarks_recolor_missing_cover_and_restart()
{
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("peer-a");
    let dir_b = tmp.path().join("peer-b");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud")).unwrap();
    let backend_a = container.device_backend(Some(SimulatedAccountToken::new("acct-loc", 1)));
    let backend_b = container.device_backend(Some(SimulatedAccountToken::new("acct-loc", 2)));

    // Missing cover on BOTH books (`with_cover = false` EPUB, coverless minimal PDF).
    // Exercise `QuillCore` storage/sync/session transport over a valid 15-page PDF and EPUB
    // (real PDF.js & pinned Foliate `epubcfi.js` parsing/resolution run in `PdfViewer.test.tsx`
    // and `Reader.test.tsx`; live turns on corpus 01 & 05 run in Mac QA).
    let epub_bytes = make_valid_epub_bytes("No Cover EPUB", "Author E", false);
    let pdf_bytes = make_valid_pdf_bytes("No Cover PDF", 15);
    let src_epub = tmp.path().join("nocover.epub");
    let src_pdf = tmp.path().join("nocover.pdf");
    fs::write(&src_epub, &epub_bytes).unwrap();
    fs::write(&src_pdf, &pdf_bytes).unwrap();

    let (_ha, core_a) = boot_disposable_core(&dir_a);
    let (_hb, core_b) = boot_disposable_core(&dir_b);
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let epub_book: books::Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_epub.to_string_lossy() }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let pdf_book: books::Book = serde_json::from_value(
        dispatch(
            Arc::clone(&core_a),
            "import_book",
            &json!({ "filePath": src_pdf.to_string_lossy() }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        pdf_book.pages,
        Some(15),
        "test PDF must have 15 real pages so p12 and p13 are in-range"
    );
    // Ensure both books explicitly have missing covers (`cover_data == None`).
    {
        let conn = core_a.db.conn.lock().unwrap();
        conn.execute(
            "UPDATE books SET cover_data = NULL WHERE id IN (?1, ?2)",
            params![epub_book.id, pdf_book.id],
        )
        .unwrap();
    }

    // Connect A (create) and B (join).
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
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    container.confirm_all_staged_uploads();
    let _ = assert_flush_completed(core_a.sync_worker.flush_now(Duration::from_secs(5), false), "line 2495");

    let check_b: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "library_sync_confirm",
            &json!({
                "previewHandle": check_b.preview.unwrap().preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    container.confirm_all_staged_uploads();
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(5), false), "line 2518");

    // Seed valid EPUB3/Foliate CFIs (verified against `public/foliate-js/epubcfi.js` in
    // `Reader.test.tsx`) and exact phone/desktop PDF locator forms on A:
    let epub_pos = "epubcfi(/6/8!/4/2[cafe\u{0301}]/2/1:0)";
    let epub_hl_range = "epubcfi(/6/4!/4/2/2,/1:0,/1:24)";
    let epub_next = "epubcfi(/6/10!/4/2/2/1:0)";
    let phone_pdf_page = "pdf:page:12";
    let phone_pdf_rect = "pdf:page:12:10.0,20.0,100.0,20.0";
    let desktop_pdf_rect = "pdf:v1:p12;r=12:10,20,110,40";
    let multipage_pdf_range = "pdf:v1:p12-13;r=12:10,20,110,40|12,4,100,16;13:30,680,66,702";
    let desktop_pdf_bm = "pdf:v1:p12";

    books::do_update_reading_progress(&epub_book.id, 34, Some(epub_pos), &core_a.db).unwrap();
    books::do_update_reading_progress(&pdf_book.id, 48, Some(phone_pdf_page), &core_a.db).unwrap();

    let hl_epub = bookmarks::do_add_highlight(
        &epub_book.id,
        epub_hl_range,
        Some("yellow"),
        Some("EPUB range note"),
        Some("EPUB selected text"),
        &core_a.db,
    )
    .unwrap();
    let hl_phone = bookmarks::do_add_highlight(
        &pdf_book.id,
        phone_pdf_rect,
        Some("yellow"),
        Some("Phone rect note"),
        Some("Phone selected text"),
        &core_a.db,
    )
    .unwrap();
    let hl_desktop = bookmarks::do_add_highlight(
        &pdf_book.id,
        desktop_pdf_rect,
        Some("blue"),
        Some("Desktop rect note"),
        Some("Desktop selected text"),
        &core_a.db,
    )
    .unwrap();
    let hl_multi = bookmarks::do_add_highlight(
        &pdf_book.id,
        multipage_pdf_range,
        Some("pink"),
        Some("Multi-page range note"),
        Some("Cross-page selection"),
        &core_a.db,
    )
    .unwrap();
    let bm_phone = bookmarks::do_add_bookmark(
        &pdf_book.id,
        phone_pdf_page,
        Some("Phone page 12"),
        &core_a.db,
    )
    .unwrap();
    let bm_desktop = bookmarks::do_add_bookmark(
        &pdf_book.id,
        desktop_pdf_bm,
        Some("Desktop page 12"),
        &core_a.db,
    )
    .unwrap();

    // Sync A -> B completely (draining all staged bursts before B opens & recolors).
    publish_and_confirm_all(&core_a, &container);
    let _ = assert_flush_completed(core_b.sync_worker.flush_now(Duration::from_secs(10), false), "line 2587");
    assert_eq!(
        commands::bookmarks::list_highlights(&core_b, epub_book.id.clone())
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        commands::bookmarks::list_highlights(&core_b, pdf_book.id.clone())
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        commands::bookmarks::list_bookmarks(&core_b, pdf_book.id.clone())
            .unwrap()
            .len(),
        2
    );

    // Open BOTH books on B with missing covers -> initial layout emits ZERO echo!
    let counter_b_before_open = load_local_state(&core_b.db).unwrap().counter;
    let open_epub: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": epub_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open_epub.opened);
    let epub_sid = open_epub.session_id.unwrap();
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({
            "id": epub_book.id,
            "progress": 34,
            "cfi": epub_pos,
            "initialLayout": true,
            "sessionId": epub_sid,
        })
        .to_string(),
    )
    .await
    .unwrap();

    let open_pdf: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open_pdf.opened);
    let pdf_sid = open_pdf.session_id.unwrap();
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({
            "id": pdf_book.id,
            "progress": 46,
            "cfi": "pdf:v1:p12",
            "initialLayout": true,
            "sessionId": pdf_sid,
        })
        .to_string(),
    )
    .await
    .unwrap();

    assert_eq!(
        load_local_state(&core_b.db).unwrap().counter,
        counter_b_before_open,
        "initial resume on EPUB and PDF must emit zero echo revisions"
    );
    assert!(list_dirty_revisions(&core_b.db).unwrap().is_empty());
    assert_eq!(
        commands::books::get_book(&core_b, pdf_book.id.clone())
            .unwrap()
            .current_cfi
            .as_deref(),
        Some(phone_pdf_page)
    );

    // Recolor ALL four highlights on B -> original IDs & exact raw locators MUST survive intact!
    for (hid, color) in [
        (&hl_epub.id, "green"),
        (&hl_phone.id, "green"),
        (&hl_desktop.id, "purple"),
        (&hl_multi.id, "yellow"),
    ] {
        dispatch(
            Arc::clone(&core_b),
            "update_highlight_color",
            &json!({ "id": hid, "color": color }).to_string(),
        )
        .await
        .unwrap();
    }

    // Final real page turn on BOTH EPUB and PDF!
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({
            "id": epub_book.id,
            "progress": 40,
            "cfi": epub_next,
            "initialLayout": false,
            "sessionId": epub_sid,
        })
        .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "update_reading_progress",
        &json!({
            "id": pdf_book.id,
            "progress": 52,
            "cfi": "pdf:v1:p13",
            "initialLayout": false,
            "sessionId": pdf_sid,
        })
        .to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "sync_close_reading_session",
        &json!({ "sessionId": epub_sid }).to_string(),
    )
    .await
    .unwrap();
    dispatch(
        Arc::clone(&core_b),
        "sync_close_reading_session",
        &json!({ "sessionId": pdf_sid }).to_string(),
    )
    .await
    .unwrap();

    // Sync B -> A completely, then SHUT DOWN and RESTART BOTH peer libraries!
    publish_and_confirm_all(&core_b, &container);
    let _ = assert_flush_completed(core_a.sync_worker.flush_now(Duration::from_secs(10), false), "line 2739");
    core_a.shutdown();
    core_b.shutdown();

    let (_ha2, core_a2) = boot_disposable_core(&dir_a);
    let (_hb2, core_b2) = boot_disposable_core(&dir_b);
    core_a2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_b2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));

    for core in [&core_a2, &core_b2] {
        let eb = commands::books::get_book(core, epub_book.id.clone()).unwrap();
        assert_eq!(eb.progress, 40);
        assert_eq!(eb.current_cfi.as_deref(), Some(epub_next));
        assert!(eb.cover_data.is_none());

        let pb = commands::books::get_book(core, pdf_book.id.clone()).unwrap();
        assert_eq!(pb.progress, 52);
        assert_eq!(pb.current_cfi.as_deref(), Some("pdf:v1:p13"));
        assert!(pb.cover_data.is_none());

        let epub_hls = commands::bookmarks::list_highlights(core, epub_book.id.clone()).unwrap();
        assert_eq!(epub_hls.len(), 1);
        assert_eq!(epub_hls[0].id, hl_epub.id);
        assert_eq!(epub_hls[0].cfi_range, epub_hl_range);
        assert_eq!(epub_hls[0].color, "green");

        let pdf_hls: BTreeMap<String, (String, String)> =
            commands::bookmarks::list_highlights(core, pdf_book.id.clone())
                .unwrap()
                .into_iter()
                .map(|h| (h.id, (h.cfi_range, h.color)))
                .collect();
        assert_eq!(
            pdf_hls.get(&hl_phone.id),
            Some(&(phone_pdf_rect.to_string(), "green".to_string()))
        );
        assert_eq!(
            pdf_hls.get(&hl_desktop.id),
            Some(&(desktop_pdf_rect.to_string(), "purple".to_string()))
        );
        assert_eq!(
            pdf_hls.get(&hl_multi.id),
            Some(&(multipage_pdf_range.to_string(), "yellow".to_string()))
        );

        let pdf_bms: BTreeMap<String, String> =
            commands::bookmarks::list_bookmarks(core, pdf_book.id.clone())
                .unwrap()
                .into_iter()
                .map(|b| (b.id, b.cfi))
                .collect();
        assert_eq!(pdf_bms.get(&bm_phone.id).map(String::as_str), Some(phone_pdf_page));
        assert_eq!(pdf_bms.get(&bm_desktop.id).map(String::as_str), Some(desktop_pdf_bm));
    }

    assert_eq!(
        load_replica_state(&core_a2.db).unwrap(),
        load_replica_state(&core_b2.db).unwrap()
    );
    core_a2.shutdown();
    core_b2.shutdown();
}

// =============================================================================
// 6. SYN-08 Regression: Synthetic Harness One-Click Retry Flow (with possible
//    250ms harness.json observer wakeup; strict zero-callback worker timer
//    proof is in test 6b below)
// =============================================================================

#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
#[tokio::test]
async fn m6_syn08_synthetic_one_click_retry_and_still_open_reader() {
    use crate::sync::reconcile::{load_download_queue, AssetKind, DownloadStatus};
    use crate::sync::test_harness::{
        SYNTHETIC_HARNESS_AUDIT_FILE, SYNTHETIC_HARNESS_CONFIG_FILE,
        SYNTHETIC_HARNESS_CONTAINER_DIR, SYNTHETIC_HARNESS_DIR_NAME, SYNTHETIC_HARNESS_MARKER,
    };

    let tmp = TempDir::new().unwrap();
    let profile_a = tmp.path().join("syn08-mac-a");
    let profile_b = tmp.path().join("syn08-mac-b");
    let harness_a = profile_a.join("appdata").join(SYNTHETIC_HARNESS_DIR_NAME);
    let harness_b = profile_b.join("appdata").join(SYNTHETIC_HARNESS_DIR_NAME);
    let docs_a = harness_a.join(SYNTHETIC_HARNESS_CONTAINER_DIR).join("Documents");
    let docs_b = harness_b.join(SYNTHETIC_HARNESS_CONTAINER_DIR).join("Documents");
    fs::create_dir_all(&docs_a).unwrap();
    fs::create_dir_all(&docs_b).unwrap();

    let write_cfg = |harness: &Path, val: serde_json::Value| {
        let cfg_path = harness.join(SYNTHETIC_HARNESS_CONFIG_FILE);
        let tmp_path = harness.join(format!("{SYNTHETIC_HARNESS_CONFIG_FILE}.tmp"));
        fs::write(&tmp_path, serde_json::to_vec_pretty(&val).unwrap()).unwrap();
        fs::rename(&tmp_path, &cfg_path).unwrap();
    };

    write_cfg(
        &harness_a,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-syn08-acct",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );

    // Mac A imports a PDF with an explicit cover and saves page 12 position.
    let (_ha, core_a) = boot_disposable_core(&profile_a);
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    // First connect Mac A and Mac B on a shared library with one seed EPUB so
    // Mac B's worker is active (matching live SYN-08 where an active device
    // receives a new interrupted PDF under low-space + evicted-hold faults).
    let seed_epub = tmp.path().join("syn08-seed.epub");
    fs::write(
        &seed_epub,
        make_valid_epub_bytes("SYN08 Seed Book", "Seed Author", false),
    )
    .unwrap();
    let _seed_book =
        commands::books::import_book(&core_a, seed_epub.to_string_lossy().into_owned()).unwrap();

    let check_a: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_a), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let prev_a = check_a.preview.unwrap();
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
    let lib_id = load_active_destination(&core_a.db)
        .unwrap()
        .expect("active destination")
        .destination
        .library_id
        .as_str()
        .to_string();
    assert_eq!(lib_id, "default");
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    let st_a0 = wait_settled_status(Arc::clone(&core_a), "up_to_date").await;
    assert_eq!(st_a0.state, "up_to_date");

    copy_dir_recursive(&docs_a, &docs_b);
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-syn08-acct",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true
        }),
    );

    let (hb, core_b) = boot_disposable_core(&profile_b);
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    let check_b: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let prev_b = check_b.preview.unwrap();
    let _: ConfirmSyncResult = serde_json::from_value(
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
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    let st_b0 = wait_settled_status(Arc::clone(&core_b), "up_to_date").await;
    assert_eq!(st_b0.state, "up_to_date");

    // Now Mac A imports a PDF (PDFium renders its cover automatically), saves
    // page 12, and syncs.
    let pdf_bytes = make_valid_pdf_bytes("SYN08 Interrupted PDF", 15);
    let pdf_digest = Sha256Digest::from_bytes(&pdf_bytes);
    let pdf_src = tmp.path().join("syn08-source.pdf");
    fs::write(&pdf_src, &pdf_bytes).unwrap();
    let pdf_book =
        commands::books::import_book(&core_a, pdf_src.to_string_lossy().into_owned()).unwrap();
    let cover_bytes: Vec<u8> = core_a
        .db
        .reader()
        .query_row(
            "SELECT cover_data FROM books WHERE id = ?1",
            params![pdf_book.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!cover_bytes.is_empty(), "imported PDF must have cover bytes");
    let cover_digest = Sha256Digest::from_bytes(&cover_bytes);
    commands::books::update_reading_progress(
        &core_a,
        pdf_book.id.clone(),
        42,
        Some("pdf:v1:p12".into()),
        false,
    )
    .unwrap();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    let st_a = wait_settled_status(Arc::clone(&core_a), "up_to_date").await;
    assert_eq!(st_a.state, "up_to_date");

    // Copy A's updated container to B, evict BOTH PDF and cover, enforce
    // 1-byte disk space and hold downloads (`autoMaterializeOnDownload: false`).
    copy_dir_recursive(&docs_a, &docs_b);
    let lib_parsed = LibraryId::parse(&lib_id).unwrap();
    let pdf_blob_rel = format!(
        "Documents/{}",
        ObjectKey::blob(lib_parsed.clone(), pdf_digest.clone()).as_str()
    );
    let cover_blob_rel = format!("Documents/{}", ObjectKey::blob(lib_parsed, cover_digest).as_str());
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-syn08-acct",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": false,
            "listingComplete": true,
            "availableDiskBytes": 1,
            "evictedPaths": [pdf_blob_rel, cover_blob_rel]
        }),
    );
    let _ = sync_now_settled(Arc::clone(&core_b)).await;

    // 1. Low disk space surfaces honestly as `low_space` (never `unavailable` or `downloading`).
    let open_low: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!open_low.opened);
    assert_eq!(open_low.book_availability, "low_space");
    assert_eq!(open_low.error_code.as_deref(), Some("low_disk_space"));

    // 2. Lift disk limit and unhold ONLY cover while PDF stays evicted + held:
    //    independent cover installs while PDF remains visibly `downloading`.
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-syn08-acct",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": false,
            "listingComplete": true,
            "evictedPaths": [pdf_blob_rel]
        }),
    );
    let _ = dispatch(
        Arc::clone(&core_b),
        "library_sync_retry",
        "{}",
    )
    .await
    .unwrap();
    let open_cover_ready: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!open_cover_ready.opened);
    assert_eq!(
        open_cover_ready.cover_availability, "ready",
        "independent cover must recover while PDF stays held"
    );
    assert_eq!(
        open_cover_ready.book_availability, "downloading",
        "acknowledged held placeholder must stay visibly pending (not Download failed)"
    );
    assert!(open_cover_ready.error_code.is_none());

    // 3. Release the PDF hold (`autoMaterializeOnDownload: true` — NO file event!).
    //    Issue ONE single `library_sync_retry_book` click.
    write_cfg(
        &harness_b,
        json!({
            "marker": SYNTHETIC_HARNESS_MARKER,
            "accountId": "synth-syn08-acct",
            "autoConfirmUploads": true,
            "autoMaterializeOnDownload": true,
            "listingComplete": true,
            "evictedPaths": [pdf_blob_rel]
        }),
    );
    hb.events.lock().unwrap().clear();

    let st_after_one_click: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "library_sync_retry_book",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    // Immediately after the single Retry click (before the ~500ms bounded re-check
    // completes, or if it already installed), the book MUST NEVER be shown as
    // `failed` / Download failed!
    assert!(
        st_after_one_click
            .connected_library
            .as_ref()
            .unwrap()
            .failed_downloads
            .is_empty(),
        "single Retry must not classify acknowledged placeholder wait as failed_downloads: {:?}",
        st_after_one_click.connected_library
    );
    let open_after_click: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(
        open_after_click.book_availability == "downloading"
            || open_after_click.book_availability == "ready",
        "immediately after 1 Retry, reader must stay visibly pending or ready, got {:?}",
        open_after_click
    );
    if !open_after_click.opened {
        let active_b = crate::sync::publish::load_active_destination(&core_b.db)
            .unwrap()
            .unwrap();
        let queue_after_click = load_download_queue(&core_b.db, &active_b.destination).unwrap();
        // If still queued (has not drained yet on a fast observer/timer wakeup),
        // it may be `Pending` or `InProgress`, NEVER `Failed`. Strict
        // zero-callback `Pending` observation is tested in test 6b below.
        if let Some(pdf_row) = queue_after_click
            .iter()
            .find(|e| e.book_id == pdf_book.id && e.asset_kind == AssetKind::BookFile)
        {
            assert_ne!(
                pdf_row.status,
                DownloadStatus::Failed,
                "post-Retry row must not fail during acknowledged wait: {pdf_row:?}"
            );
            if pdf_row.status == DownloadStatus::Pending {
                assert!(pdf_row.next_retry_at.is_some());
            }
        }
    }

    // With one Retry click (no second click; either bounded worker re-check or
    // synthetic harness.json observer wakeup may run), wait until BOTH status is
    // `up_to_date` with 0 pending downloads AND `sync:library-updated`
    // (`bookFileIds`) has been observed.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_file_updated_event = false;
    loop {
        {
            let evs = hb.events.lock().unwrap();
            if evs.iter().any(|(name, payload)| {
                name == "sync:library-updated"
                    && payload
                        .get("bookFileIds")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(&pdf_book.id)))
            }) {
                saw_file_updated_event = true;
            }
        }
        let st_poll: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_b), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        if st_poll.state == "up_to_date"
            && st_poll
                .connected_library
                .as_ref()
                .is_some_and(|c| c.pending_downloads == 0)
            && saw_file_updated_event
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "one-click Retry did not finish installing PDF and emit bookFileIds; last status={st_poll:?} saw_event={saw_file_updated_event}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Reuse `open_after_click` if it already opened on a fast wakeup so we
    // never leave a duplicate reading session UUID open!
    let open_resumed: OpenReadingSessionResult = if open_after_click.opened {
        open_after_click
    } else {
        serde_json::from_value(
            dispatch(
                Arc::clone(&core_b),
                "sync_open_reading_session",
                &json!({ "bookId": pdf_book.id }).to_string(),
            )
            .await
            .unwrap(),
        )
        .unwrap()
    };
    assert!(open_resumed.opened);
    assert_eq!(open_resumed.book_availability, "ready");
    assert_eq!(open_resumed.cover_availability, "ready");
    assert_eq!(
        open_resumed
            .position
            .as_ref()
            .and_then(|p| p.locator.as_deref()),
        Some("pdf:v1:p12")
    );
    let installed_pdf_path = core_b
        .local_dir
        .join(commands::books::get_book(&core_b, pdf_book.id.clone()).unwrap().file_path);
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(&installed_pdf_path).unwrap()),
        pdf_digest
    );

    // Audit check: bounded start_downloading count (no busy loop).
    let audit_text = fs::read_to_string(harness_b.join(SYNTHETIC_HARNESS_AUDIT_FILE)).unwrap();
    let pdf_start_downloads = audit_text
        .lines()
        .filter(|l| l.contains("\"op\":\"start_downloading\"") && l.contains(&pdf_blob_rel))
        .count();
    assert!(
        (1..=3).contains(&pdf_start_downloads),
        "bounded placeholder wait must not busy-loop start_downloading (got {pdf_start_downloads})"
    );

    // 4. Closed-reader safety: close the reading session cleanly and assert
    //    zero active reading sessions remain on background arrival of a second
    //    book (frontend unmount/unsubscribe is also verified in Reader.test.tsx).
    let session_id = open_resumed.session_id.expect("opened session id");
    let _ = dispatch(
        Arc::clone(&core_b),
        "sync_close_reading_session",
        &json!({ "sessionId": session_id }).to_string(),
    )
    .await
    .unwrap();
    assert!(
        core_b.reading_sessions.lock().unwrap().is_empty(),
        "closing the reading session must leave zero active sessions"
    );
    let second_pdf = tmp.path().join("syn08-second.pdf");
    fs::write(&second_pdf, make_valid_pdf_bytes("SYN08 Closed Reader Second", 3)).unwrap();
    let book2 =
        commands::books::import_book(&core_a, second_pdf.to_string_lossy().into_owned()).unwrap();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    let _ = wait_settled_status(Arc::clone(&core_a), "up_to_date").await;
    copy_dir_recursive(&docs_a, &docs_b);
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    let st_b2 = wait_settled_status(Arc::clone(&core_b), "up_to_date").await;
    assert_eq!(st_b2.state, "up_to_date");
    assert!(commands::books::get_book(&core_b, book2.id).is_ok());
    assert!(
        core_b.reading_sessions.lock().unwrap().is_empty(),
        "background download arrival must NOT reopen a closed reading session"
    );

    core_a.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 6b. SYN-08 Regression: Deterministic Worker Bounded Placeholder Re-check
//     Without Any Observer Callback, File Event, or Second Retry Click
// =============================================================================

#[tokio::test]
async fn m6_syn08_worker_bounded_placeholder_recheck_without_callback_or_second_retry() {
    use crate::sync::publish::load_active_destination;
    use crate::sync::reconcile::{load_download_queue, AssetKind, DownloadStatus};

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-syn08-worker")).unwrap();
    let backend_a = container.device_backend(Some(SimulatedAccountToken::new("acct-w08", 1)));
    let backend_b = container.device_backend(Some(SimulatedAccountToken::new("acct-w08", 2)));

    let (_ha, core_a) = boot_disposable_core(&tmp.path().join("dev-w-a"));
    let (hb, core_b) = boot_disposable_core(&tmp.path().join("dev-w-b"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    // Long 60s ordinary periodic sweep proves the install happens on the
    // bounded ~500ms placeholder timer, NOT the 60s ordinary periodic sweep!
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    let seed_epub = tmp.path().join("w08-seed.epub");
    fs::write(
        &seed_epub,
        make_valid_epub_bytes("W08 Seed", "Author", false),
    )
    .unwrap();
    let _ = commands::books::import_book(&core_a, seed_epub.to_string_lossy().into_owned()).unwrap();

    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_a), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let prev_a = chk_a.preview.unwrap();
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
    let lib_id = load_active_destination(&core_a.db)
        .unwrap()
        .expect("active destination")
        .destination
        .library_id
        .as_str()
        .to_string();
    assert_eq!(lib_id, "default");
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    publish_and_confirm_all(&core_a, &container);

    let chk_b: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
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
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    publish_and_confirm_all(&core_b, &container);

    // Mac A imports PDF + saves page 12 and publishes.
    let pdf_bytes = make_valid_pdf_bytes("W08 Timer PDF", 15);
    let pdf_digest = Sha256Digest::from_bytes(&pdf_bytes);
    let pdf_src = tmp.path().join("w08.pdf");
    fs::write(&pdf_src, &pdf_bytes).unwrap();
    let pdf_book =
        commands::books::import_book(&core_a, pdf_src.to_string_lossy().into_owned()).unwrap();
    commands::books::update_reading_progress(
        &core_a,
        pdf_book.id.clone(),
        55,
        Some("pdf:v1:p12".into()),
        false,
    )
    .unwrap();
    publish_and_confirm_all(&core_a, &container);

    // Evict and hold the PDF on Mac B (no observer callback will fire!).
    let lib_parsed = LibraryId::parse(&lib_id).unwrap();
    let pdf_key = ObjectKey::blob(lib_parsed, pdf_digest.clone());
    backend_b.set_auto_materialize_on_download(false);
    backend_b.mark_evicted(&pdf_key);

    // Single pass discovers metadata, requests download, and keeps the book
    // visibly Pending (`downloading`) with a scheduled bounded re-check.
    let _ = assert_flush_completed(
        core_b.sync_worker.flush_now(Duration::from_secs(10), false),
        "held PDF initial pass",
    );
    let active_b = load_active_destination(&core_b.db).unwrap().unwrap();
    let q_held = load_download_queue(&core_b.db, &active_b.destination).unwrap();
    let pdf_row = q_held
        .iter()
        .find(|e| e.book_id == pdf_book.id && e.asset_kind == AssetKind::BookFile)
        .expect("held PDF must remain queued");
    assert_eq!(pdf_row.status, DownloadStatus::Pending);
    assert!(pdf_row.next_retry_at.is_some());

    let open_waiting: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!open_waiting.opened);
    assert_eq!(open_waiting.book_availability, "downloading");
    assert!(open_waiting.error_code.is_none());

    // Materialize the blob directly WITHOUT emitting any observer callback,
    // WITHOUT calling `flush_now`, and WITHOUT a second Retry!
    hb.events.lock().unwrap().clear();
    let released_at = Instant::now();
    backend_b.materialize_download(&pdf_key);

    // The worker's own bounded placeholder re-check timer must wake well
    // ahead of the 60s `periodic_interval`, verify SHA-256, install the PDF,
    // and emit `sync:library-updated` with `bookFileIds`!
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_file_event = false;
    loop {
        {
            let evs = hb.events.lock().unwrap();
            if evs.iter().any(|(name, payload)| {
                name == "sync:library-updated"
                    && payload
                        .get("bookFileIds")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(&pdf_book.id)))
            }) {
                saw_file_event = true;
            }
        }
        let q_now = load_download_queue(&core_b.db, &active_b.destination).unwrap();
        if saw_file_event
            && q_now
                .iter()
                .all(|e| !(e.book_id == pdf_book.id && e.asset_kind == AssetKind::BookFile))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker bounded placeholder re-check timer did not install materialized PDF without a callback"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(
        released_at.elapsed() < Duration::from_secs(5),
        "must complete via bounded placeholder timer, not 60s periodic sweep"
    );
    assert_eq!(
        core_b.sync_worker.status().last_trigger.as_deref(),
        Some("periodic"),
        "bounded placeholder re-check runs on the worker's Periodic trigger"
    );

    let open_ready: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open_ready.opened);
    assert_eq!(open_ready.book_availability, "ready");
    assert_eq!(
        open_ready
            .position
            .as_ref()
            .and_then(|p| p.locator.as_deref()),
        Some("pdf:v1:p12")
    );
    let installed_path = core_b
        .local_dir
        .join(commands::books::get_book(&core_b, pdf_book.id.clone()).unwrap().file_path);
    assert_eq!(
        Sha256Digest::from_bytes(&fs::read(&installed_path).unwrap()),
        pdf_digest
    );

    core_a.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 7. SYN-08 Regression: Deterministic Bounded Backoff, Persistent Failure,
//    Real Errors (Low Disk, Offline, Quota), Corrupt Bytes, Cancel, & Cover
// =============================================================================

#[tokio::test]
async fn m6_syn08_placeholder_backoff_bounds_persistent_failure_real_errors_corrupt_and_cancel() {
    use crate::sync::publish::load_active_destination;
    use crate::sync::reconcile::{
        cancel_download, load_download_queue, retry_download, AssetKind, DownloadStatus,
    };

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-syn08")).unwrap();
    let lib = LibraryId::parse("lib-syn08-det").unwrap();
    let tok_a = SimulatedAccountToken::new("acct-syn08", 1);
    let tok_b = SimulatedAccountToken::new("acct-syn08", 2);
    let backend_a = container.device_backend(Some(tok_a.clone()));
    let backend_b = container.device_backend(Some(tok_b.clone()));

    let (_ha, core_a) = boot_disposable_core(&tmp.path().join("dev-a"));
    let (_hb, core_b) = boot_disposable_core(&tmp.path().join("dev-b"));
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));

    let pdf_bytes = make_valid_pdf_bytes("SYN08 Deterministic PDF", 15);
    let pdf_digest = Sha256Digest::from_bytes(&pdf_bytes);
    let cover_bytes = make_valid_png_bytes(60, 140, 220);
    let cover_digest = Sha256Digest::from_bytes(&cover_bytes);
    let pdf_src = tmp.path().join("det.pdf");
    fs::write(&pdf_src, &pdf_bytes).unwrap();
    let pdf_book =
        commands::books::import_book(&core_a, pdf_src.to_string_lossy().into_owned()).unwrap();
    core_a
        .db
        .with_tx(|tx| {
            tx.execute(
                "UPDATE books SET cover_data = ?1, cover_path = NULL WHERE id = ?2",
                params![cover_bytes.as_slice(), pdf_book.id],
            )?;
            Ok(())
        })
        .unwrap();

    // Publish from A directly via IcloudProvider.
    let consent =
        IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    capture_initial_library(&core_a.db).unwrap();
    capture_initial_library(&core_b.db).unwrap();
    let (token_a, bound_a, resolved_a) = bind_icloud_destination(
        &core_a.db,
        &core_a.secrets,
        backend_a.as_ref(),
        false,
        &consent,
        lib.clone(),
    )
    .unwrap();
    let (token_b, bound_b, resolved_b) = bind_icloud_destination(
        &core_b.db,
        &core_b.secrets,
        backend_b.as_ref(),
        false,
        &consent,
        lib.clone(),
    )
    .unwrap();
    let acct_a_id = token_a.destination.account_id.clone();
    let acct_b_id = token_b.destination.account_id.clone();

    let mut prov_a = IcloudProvider::new(
        Arc::clone(&backend_a),
        resolved_a,
        lib.clone(),
        bound_a,
        tmp.path().join("stage-a"),
        IcloudProviderConfig::default(),
    )
    .unwrap();
    let _ = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_a_id.clone()),
            now_ms: Some(2_000),
            ..Default::default()
        },
    )
    .unwrap();
    container.confirm_all_staged_uploads();
    let rep_a_done = reconcile(
        &core_a.db,
        &token_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_a_id),
            now_ms: Some(3_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep_a_done.verified_complete);

    let pdf_key = ObjectKey::blob(lib.clone(), pdf_digest);
    let cover_key = ObjectKey::blob(lib.clone(), cover_digest);

    // Evict ONLY the PDF on B (cover stays materialized) and keep it permanently held.
    backend_b.set_auto_materialize_on_download(false);
    backend_b.mark_evicted(&pdf_key);

    let mut prov_b = IcloudProvider::new(
        Arc::clone(&backend_b),
        resolved_b,
        lib.clone(),
        bound_b,
        tmp.path().join("stage-b"),
        IcloudProviderConfig {
            min_free_space_bytes: 1_024,
            ..IcloudProviderConfig::default()
        },
    )
    .unwrap();

    // Pass 1 (t = 10_000): cover installs independently; PDF enters bounded pending wait (+500ms).
    let r1 = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Launch,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(10_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r1.downloads.installed_covers, 1);
    assert_eq!(r1.downloads.installed_books, 0);
    assert_eq!(r1.downloads.failed, 0);
    assert_eq!(r1.downloads.pending_placeholders, 1);
    assert_eq!(r1.downloads.earliest_placeholder_recheck_at, Some(10_500));

    let active_b = load_active_destination(&core_b.db).unwrap().unwrap();
    let q1 = load_download_queue(&core_b.db, &active_b.destination).unwrap();
    assert_eq!(q1.len(), 1);
    assert_eq!(q1[0].status, DownloadStatus::Pending);
    assert_eq!(q1[0].attempt_count, 1);
    assert_eq!(q1[0].next_retry_at, Some(10_500));
    let open1: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open1.book_availability, "downloading");
    assert_eq!(open1.cover_availability, "ready");
    assert!(open1.error_code.is_none());
    let st1: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(st1.connected_library.unwrap().failed_downloads.is_empty());

    // Early RemoteNotification burst (6 unrelated notifications BEFORE
    // next_retry_at = 10_500): MUST preserve attempt_count = 1 and
    // next_retry_at = 10_500 instead of burning timeout budget early!
    for notif_ts in [10_050, 10_100, 10_150, 10_200, 10_250, 10_300] {
        let r_notif = reconcile(
            &core_b.db,
            &token_b,
            PublicationRuntimeMode::Production,
            &mut prov_b,
            ReconcileTrigger::RemoteNotification,
            &ReconcileOptions {
                observed_account_id: Some(acct_b_id.clone()),
                now_ms: Some(notif_ts),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r_notif.downloads.failed, 0);
        assert_eq!(r_notif.downloads.pending_placeholders, 1);
        assert_eq!(r_notif.downloads.earliest_placeholder_recheck_at, Some(10_500));
        let q_n = load_download_queue(&core_b.db, &active_b.destination).unwrap();
        assert_eq!(q_n[0].status, DownloadStatus::Pending);
        assert_eq!(q_n[0].attempt_count, 1);
        assert_eq!(q_n[0].next_retry_at, Some(10_500));
    }

    // Early Periodic pass before next_retry_at (t = 10_350): MUST NOT busy-loop!
    backend_b.clear_download_requests();
    let r_early = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Periodic,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(10_350),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_early.downloads.pending_placeholders, 1);
    assert_eq!(r_early.downloads.earliest_placeholder_recheck_at, Some(10_500));
    assert!(backend_b.download_requests().is_empty());

    // Passes 2..=5 follow exact exponential bounds [1_000, 2_000, 4_000, 8_000] ms
    // without issuing duplicate start_downloading calls while AlreadyInFlight.
    let expected_steps: [(i64, u64, i64); 4] = [
        (10_500, 2, 11_500),
        (11_500, 3, 13_500),
        (13_500, 4, 17_500),
        (17_500, 5, 25_500),
    ];
    for (ts, exp_attempts, exp_next) in expected_steps {
        let rep = reconcile(
            &core_b.db,
            &token_b,
            PublicationRuntimeMode::Production,
            &mut prov_b,
            ReconcileTrigger::Periodic,
            &ReconcileOptions {
                observed_account_id: Some(acct_b_id.clone()),
                now_ms: Some(ts),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.downloads.failed, 0);
        assert_eq!(rep.downloads.pending_placeholders, 1);
        assert_eq!(rep.downloads.earliest_placeholder_recheck_at, Some(exp_next));
        let q = load_download_queue(&core_b.db, &active_b.destination).unwrap();
        assert_eq!(q[0].status, DownloadStatus::Pending);
        assert_eq!(q[0].attempt_count, exp_attempts);
        assert_eq!(q[0].next_retry_at, Some(exp_next));
    }

    // Pass 6 (t = 25_500): bounded wait exhausted -> promotes honestly to `Failed`!
    let r_timeout = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Periodic,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(25_500),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_timeout.downloads.failed, 1);
    assert_eq!(r_timeout.downloads.pending_placeholders, 0);
    assert_eq!(r_timeout.downloads.earliest_placeholder_recheck_at, None);
    let q_timeout = load_download_queue(&core_b.db, &active_b.destination).unwrap();
    assert_eq!(q_timeout[0].status, DownloadStatus::Failed);
    assert!(q_timeout[0]
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("placeholder_pending_timeout")));
    let open_timeout: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open_timeout.book_availability, "failed");
    assert_eq!(open_timeout.error_code.as_deref(), Some("unavailable"));
    let st_timeout: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_timeout.connected_library.unwrap().failed_downloads.len(), 1);

    // Real error 1: Low disk space -> immediate `low_space` (never `downloading`).
    retry_download(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &pdf_book.id,
        AssetKind::BookFile,
    )
    .unwrap();
    backend_b.set_available_disk_bytes(Some(100));
    prov_b.set_force_download_retry(true);
    let r_low = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(30_000),
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    prov_b.set_force_download_retry(false);
    assert_eq!(r_low.downloads.failed, 1);
    assert_eq!(r_low.downloads.pending_placeholders, 0);
    let open_low: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open_low.book_availability, "low_space");
    assert_eq!(open_low.error_code.as_deref(), Some("low_disk_space"));
    backend_b.set_available_disk_bytes(Some(100 * 1024 * 1024));

    // Real error 2: Offline -> immediate `offline`.
    retry_download(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &pdf_book.id,
        AssetKind::BookFile,
    )
    .unwrap();
    backend_b.set_download_error(&pdf_key, IcloudTransferErrorKind::Offline, "offline");
    let r_off = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(35_000),
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_off.downloads.failed, 1);
    let open_off: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open_off.book_availability, "offline");
    assert_eq!(open_off.error_code.as_deref(), Some("offline"));

    // Real error 3: Quota exceeded -> immediate `failed` with `quota_exceeded`.
    retry_download(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &pdf_book.id,
        AssetKind::BookFile,
    )
    .unwrap();
    backend_b.set_download_error(
        &pdf_key,
        IcloudTransferErrorKind::QuotaExceeded,
        "quota_exceeded",
    );
    let r_quota = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(40_000),
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_quota.downloads.failed, 1);
    let open_quota: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open_quota.book_availability, "failed");
    assert_eq!(open_quota.error_code.as_deref(), Some("quota_exceeded"));
    backend_b.clear_download_error(&pdf_key);

    // Real error 4: Corrupt materialized bytes -> verification rejects without installing!
    let blob_path = container
        .container_root()
        .join("Documents")
        .join(pdf_key.as_str());
    let mut corrupt_bytes = pdf_bytes.clone();
    corrupt_bytes[0] ^= 0xFF;
    fs::write(&blob_path, &corrupt_bytes).unwrap();
    backend_b.materialize_download(&pdf_key);
    retry_download(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &pdf_book.id,
        AssetKind::BookFile,
    )
    .unwrap();
    let r_corrupt = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(45_000),
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_corrupt.downloads.failed, 1);
    assert_eq!(r_corrupt.downloads.installed_books, 0);
    let open_corrupt: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open_corrupt.book_availability, "failed");
    assert_eq!(
        open_corrupt.error_code.as_deref(),
        Some("verification_failed")
    );

    // Real cancellation: cancels cleanly and never schedules placeholder re-check.
    fs::write(&blob_path, &pdf_bytes).unwrap();
    assert!(cancel_download(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &pdf_book.id,
        AssetKind::BookFile,
    )
    .unwrap());
    let r_cancel = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Periodic,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(50_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_cancel.downloads.skipped_cancelled, 1);
    assert_eq!(r_cancel.downloads.earliest_placeholder_recheck_at, None);
    let open_cancel: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(open_cancel.book_availability, "disconnected");

    // Clean recovery after restoring valid bytes and retrying; also verify
    // independent evicted cover stays `downloading` without blocking a valid book.
    retry_download(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &pdf_book.id,
        AssetKind::BookFile,
    )
    .unwrap();
    let r_ok = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id.clone()),
            now_ms: Some(55_000),
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_ok.downloads.installed_books, 1);
    assert!(r_ok.verified_complete);

    // Clear local cover and evict cover blob -> book remains `ready` & openable
    // while cover waits independently as `downloading`.
    core_b
        .db
        .with_tx(|tx| {
            tx.execute(
                "UPDATE books SET cover_data = NULL, cover_path = NULL WHERE id = ?1",
                params![pdf_book.id],
            )?;
            Ok(())
        })
        .unwrap();
    backend_b.set_auto_materialize_on_download(false);
    backend_b.mark_evicted(&cover_key);
    let r_cov_wait = reconcile(
        &core_b.db,
        &token_b,
        PublicationRuntimeMode::Production,
        &mut prov_b,
        ReconcileTrigger::Repair,
        &ReconcileOptions {
            observed_account_id: Some(acct_b_id),
            now_ms: Some(60_000),
            force_retry_failed: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_cov_wait.downloads.pending_placeholders, 1);
    assert_eq!(r_cov_wait.downloads.failed, 0);
    let open_cov_wait: OpenReadingSessionResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "sync_open_reading_session",
            &json!({ "bookId": pdf_book.id }).to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(open_cov_wait.opened);
    assert_eq!(open_cov_wait.book_availability, "ready");
    assert_eq!(open_cov_wait.cover_availability, "downloading");

    // Acknowledged-but-not-yet-downloading startup grace: a backend whose
    // `start_downloading` returns `Ok(())` without immediately flipping
    // `is_downloading = true` (and with `downloading_error = None`) stays
    // `AlreadyInFlight` during the 3s startup grace window, then reaps honestly
    // once the grace expires!
    {
        use crate::sync::icloud::{
            resolve_icloud_container, DownloadScheduleDecision, IcloudError, IcloudSystemBackend,
            ListingResult, UbiquitousItemState,
        };
        use std::sync::atomic::AtomicI64;

        struct LaggingStartBackend {
            inner: Arc<crate::sync::icloud::simulated_backend::InjectedIcloudBackend>,
        }
        impl IcloudSystemBackend for LaggingStartBackend {
            fn resolve_container_root(
                &self,
                is_dev: bool,
                consent: &IcloudConsent,
                timeout: Duration,
            ) -> Result<std::path::PathBuf, IcloudError> {
                self.inner.resolve_container_root(is_dev, consent, timeout)
            }
            fn current_account_token(
                &self,
            ) -> Result<Option<Arc<dyn crate::sync::icloud::OpaqueAccountToken>>, IcloudError>
            {
                self.inner.current_account_token()
            }
            fn unarchive_account_token(
                &self,
                archived_bytes: &[u8],
            ) -> Result<Arc<dyn crate::sync::icloud::OpaqueAccountToken>, IcloudError> {
                self.inner.unarchive_account_token(archived_bytes)
            }
            fn list_tree(
                &self,
                container_root: &Path,
                dir: &Path,
            ) -> Result<ListingResult, IcloudError> {
                self.inner.list_tree(container_root, dir)
            }
            fn item_state(&self, path: &Path) -> Result<UbiquitousItemState, IcloudError> {
                let mut st = self.inner.item_state(path)?;
                st.is_downloading = false;
                Ok(st)
            }
            fn start_downloading(&self, path: &Path) -> Result<(), IcloudError> {
                self.inner.start_downloading(path)
            }
            fn coordinate_read(
                &self,
                path: &Path,
                without_changes: bool,
                accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
            ) -> Result<(), IcloudError> {
                self.inner.coordinate_read(path, without_changes, accessor)
            }
            fn coordinate_write(
                &self,
                path: &Path,
                for_deleting: bool,
                accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
            ) -> Result<(), IcloudError> {
                self.inner.coordinate_write(path, for_deleting, accessor)
            }
            fn available_disk_bytes(&self, path: &Path) -> Result<Option<u64>, IcloudError> {
                self.inner.available_disk_bytes(path)
            }
            fn start_observers(
                &self,
                container_root: &Path,
                on_account_change: Arc<dyn Fn() + Send + Sync>,
                on_remote_change: Arc<dyn Fn() + Send + Sync>,
            ) -> Result<Box<dyn crate::sync::icloud::IcloudObserverHandle>, IcloudError> {
                self.inner
                    .start_observers(container_root, on_account_change, on_remote_change)
            }
        }

        let lag_clock = Arc::new(AtomicI64::new(100_000));
        let lag_clock_c = Arc::clone(&lag_clock);
        let lag_backend = Arc::new(LaggingStartBackend {
            inner: Arc::clone(&backend_b),
        });
        let lag_resolved =
            resolve_icloud_container(lag_backend.as_ref(), false, &consent, Duration::from_secs(2))
                .unwrap();
        let lag_bound = lag_backend.current_account_token().unwrap().unwrap();
        let lag_prov = IcloudProvider::new(
            lag_backend,
            lag_resolved,
            lib.clone(),
            lag_bound,
            tmp.path().join("stage-lag"),
            IcloudProviderConfig {
                max_concurrent_downloads: 1,
                min_free_space_bytes: 1_024,
                download_initial_backoff_ms: 5_000,
                download_max_backoff_ms: 30_000,
                clock_ms: Arc::new(move || lag_clock_c.load(Ordering::Acquire)),
            },
        )
        .unwrap();

        assert_eq!(
            lag_prov
                .request_placeholder_download(&cover_key, false)
                .unwrap(),
            DownloadScheduleDecision::Requested
        );
        // At +500ms and +1500ms, `is_downloading` is still false with no error:
        // stays `AlreadyInFlight` within the 3_000ms startup grace window!
        lag_clock.store(100_500, Ordering::Release);
        assert_eq!(
            lag_prov
                .request_placeholder_download(&cover_key, false)
                .unwrap(),
            DownloadScheduleDecision::AlreadyInFlight
        );
        lag_clock.store(101_500, Ordering::Release);
        assert_eq!(
            lag_prov
                .request_placeholder_download(&cover_key, false)
                .unwrap(),
            DownloadScheduleDecision::AlreadyInFlight
        );
        // Past the 3_000ms grace window without starting, reaps honestly to DeferredBackoff!
        lag_clock.store(103_500, Ordering::Release);
        assert_eq!(
            lag_prov
                .request_placeholder_download(&cover_key, false)
                .unwrap(),
            DownloadScheduleDecision::DeferredBackoff
        );
    }

    // Concurrency-limit queue admission: a book waiting behind another active
    // download (`DeferredConcurrencyLimit`) for 4 checks must receive its FULL
    // 5-step active timeout budget once a slot opens and it transitions to `Requested`!
    {
        // Settle `core_b` (clearing any dirty reading status from opening `pdf_book`
        // above) BEFORE Mac A imports `book2` so `book2` is still un-downloaded
        // when we evict `cover_key` and `book2_key`.
        backend_b.materialize_download(&cover_key);
        let _ = reconcile(
            &core_b.db,
            &token_b,
            PublicationRuntimeMode::Production,
            &mut prov_b,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some(token_b.destination.account_id.clone()),
                now_ms: Some(65_000),
                force_retry_failed: true,
                ..Default::default()
            },
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let _ = reconcile(
            &core_b.db,
            &token_b,
            PublicationRuntimeMode::Production,
            &mut prov_b,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some(token_b.destination.account_id.clone()),
                now_ms: Some(66_000),
                force_retry_failed: true,
                ..Default::default()
            },
        )
        .unwrap();

        let conc_pdf = make_valid_pdf_bytes("SYN08 Concurrency Second", 4);
        let conc_digest = Sha256Digest::from_bytes(&conc_pdf);
        let conc_src = tmp.path().join("conc2.pdf");
        fs::write(&conc_src, &conc_pdf).unwrap();
        let book2 =
            commands::books::import_book(&core_a, conc_src.to_string_lossy().into_owned()).unwrap();
        let _ = reconcile(
            &core_a.db,
            &token_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some(token_a.destination.account_id.clone()),
                now_ms: Some(70_000),
                ..Default::default()
            },
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let _ = reconcile(
            &core_a.db,
            &token_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some(token_a.destination.account_id.clone()),
                now_ms: Some(71_000),
                ..Default::default()
            },
        )
        .unwrap();

        let book2_key = ObjectKey::blob(lib.clone(), conc_digest);
        backend_b.set_auto_materialize_on_download(false);
        backend_b.mark_evicted(&cover_key);
        backend_b.mark_evicted(&book2_key);
        core_b
            .db
            .with_tx(|tx| {
                tx.execute(
                    "UPDATE books SET cover_data = NULL, cover_path = NULL WHERE id = ?1",
                    params![pdf_book.id],
                )?;
                Ok(())
            })
            .unwrap();

        use crate::sync::icloud::{resolve_icloud_container, IcloudSystemBackend};
        let conc_resolved =
            resolve_icloud_container(backend_b.as_ref(), false, &consent, Duration::from_secs(2))
                .unwrap();
        let conc_bound = backend_b.current_account_token().unwrap().unwrap();
        let mut conc_prov = IcloudProvider::new(
            Arc::clone(&backend_b),
            conc_resolved,
            lib.clone(),
            conc_bound,
            tmp.path().join("stage-conc"),
            IcloudProviderConfig {
                max_concurrent_downloads: 1,
                min_free_space_bytes: 1_024,
                ..IcloudProviderConfig::default()
            },
        )
        .unwrap();

        // First receive `book2` and repair `cover_key` with `cover_key` holding
        // the single concurrency slot so `book2` hits `DeferredConcurrencyLimit`
        // for 4 due checks!
        assert_eq!(
            conc_prov
                .request_placeholder_download(&cover_key, false)
                .unwrap(),
            crate::sync::icloud::DownloadScheduleDecision::Requested
        );
        let conc_steps: [i64; 4] = [80_000, 80_500, 81_500, 83_500];
        for ts in conc_steps {
            let _ = reconcile(
                &core_b.db,
                &token_b,
                PublicationRuntimeMode::Production,
                &mut conc_prov,
                ReconcileTrigger::Periodic,
                &ReconcileOptions {
                    observed_account_id: Some(token_b.destination.account_id.clone()),
                    now_ms: Some(ts),
                    verify_local_integrity: true,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let q_pre_admit = load_download_queue(&core_b.db, &active_b.destination).unwrap();
        let b2_pre = q_pre_admit
            .iter()
            .find(|e| e.book_id == book2.id && e.asset_kind == AssetKind::BookFile)
            .expect("book2 queued behind concurrency limit");
        assert_eq!(b2_pre.status, DownloadStatus::Pending);
        assert_eq!(
            b2_pre.last_error.as_deref(),
            Some("placeholder_pending: DeferredConcurrencyLimit")
        );
        assert_eq!(b2_pre.attempt_count, 4);

        // Free the concurrency slot by materializing `cover_key`: `book2` gets
        // admitted as `Requested` and resets its active attempt budget to 1/5!
        backend_b.materialize_download(&cover_key);
        let r_admit = reconcile(
            &core_b.db,
            &token_b,
            PublicationRuntimeMode::Production,
            &mut conc_prov,
            ReconcileTrigger::Periodic,
            &ReconcileOptions {
                observed_account_id: Some(token_b.destination.account_id.clone()),
                now_ms: Some(87_500),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r_admit.downloads.installed_covers, 1);
        assert_eq!(r_admit.downloads.failed, 0);
        let q_admitted = load_download_queue(&core_b.db, &active_b.destination).unwrap();
        let b2_adm = q_admitted
            .iter()
            .find(|e| e.book_id == book2.id && e.asset_kind == AssetKind::BookFile)
            .expect("book2 admitted to active slot");
        assert_eq!(b2_adm.status, DownloadStatus::Pending);
        assert_eq!(
            b2_adm.last_error.as_deref(),
            Some("placeholder_pending: Requested")
        );
        assert_eq!(
            b2_adm.attempt_count, 1,
            "newly admitted Requested item must start fresh with full timeout budget (attempt 1/5)"
        );
        assert_eq!(b2_adm.next_retry_at, Some(88_000));
    }

    core_a.shutdown();
    core_b.shutdown();
}

// =============================================================================
// 8. SYN-09 Regression: Sibling Ambiguity Stops Outbound Writes & Pruning
//    Across Stable Ambiguity, Disconnect, Rejoin (No Publishing/Resume Loop),
//    Restart, and Recovery Once Ambiguity Clears
// =============================================================================

#[tokio::test]
async fn m6_syn09_sibling_ambiguity_stops_writes_and_pruning_across_disconnect_rejoin_and_recovery() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("syn09-a");
    let dir_b = tmp.path().join("syn09-b");
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-syn09")).unwrap();
    let backend_a = container.device_backend(Some(SimulatedAccountToken::new("acct-syn09", 1)));
    let backend_b = container.device_backend(Some(SimulatedAccountToken::new("acct-syn09", 2)));

    let (_ha, core_a) = boot_disposable_core(&dir_a);
    let (_hb, core_b) = boot_disposable_core(&dir_b);
    core_a
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_a), Some(false));
    core_b
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_a
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_b
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));

    // 1. Mac A creates library with one EPUB, Mac B joins, and Mac B publishes
    //    4 confirmed generations so older manifests exist for potential pruning.
    let epub_path = tmp.path().join("syn09.epub");
    fs::write(
        &epub_path,
        make_valid_epub_bytes("SYN09 Sibling Guard", "SYN09 Author", true),
    )
    .unwrap();
    let book_a =
        commands::books::import_book(&core_a, epub_path.to_string_lossy().into_owned()).unwrap();

    let chk_a: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_a), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    let prev_a = chk_a.preview.unwrap();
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
    let lib_id = load_active_destination(&core_a.db)
        .unwrap()
        .expect("active destination")
        .destination
        .library_id
        .as_str()
        .to_string();
    assert_eq!(lib_id, "default");
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_a)).await;
    publish_and_confirm_all(&core_a, &container);

    let chk_b: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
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
    container.confirm_all_staged_uploads();
    let _ = sync_now_settled(Arc::clone(&core_b)).await;
    publish_and_confirm_all(&core_b, &container);

    // Disable pruning authority during setup so Mac B retains >3 confirmed
    // manifests (genuinely eligible for pruning once authority is re-enabled!).
    backend_b.set_authoritative_for_pruning(false);
    for pct in [10, 20, 30, 40, 50] {
        commands::books::update_reading_progress(
            &core_b,
            book_a.id.clone(),
            pct,
            Some(format!("epubcfi(/6/2!/4/{pct})")),
            false,
        )
        .unwrap();
        publish_and_confirm_all(&core_b, &container);
    }

    let writer_b_id = load_local_state(&core_b.db).unwrap().writer_id;
    let b_manifests_dir = container.container_root().join(format!(
        "Documents/v2/libraries/{lib_id}/writers/{}/manifests",
        writer_b_id
    ));
    let count_manifests = |dir: &Path| -> usize {
        fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
                    .count()
            })
            .unwrap_or(0)
    };
    let b_manifests_before_sibling = count_manifests(&b_manifests_dir);
    assert!(
        b_manifests_before_sibling > crate::sync::reconcile::RETAINED_CONFIRMED_GENERATIONS,
        "setup must retain >{} confirmed B manifests before sibling injection (got {b_manifests_before_sibling})",
        crate::sync::reconcile::RETAINED_CONFIRMED_GENERATIONS
    );

    let st_clean: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_clean.state, "up_to_date");
    let verified_before = st_clean
        .connected_library
        .as_ref()
        .unwrap()
        .last_verified_sync_at
        .expect("verified sync timestamp before sibling");

    // 2. Re-enable pruning authority WITH the sibling present and install a
    //    provider mutation hook counting every coordinated write/delete on B.
    backend_b.set_authoritative_for_pruning(true);
    let sibling_id = "lib-sibling-syn09";
    let sibling_dir = container
        .container_root()
        .join(format!("Documents/v2/libraries/{sibling_id}/writers"));
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::write(sibling_dir.join("placeholder.json"), b"{}").unwrap();

    let bound_lib_dir = container
        .container_root()
        .join(format!("Documents/v2/libraries/{lib_id}"));
    let snapshot_tree = |root: &Path| -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(rd) = fs::read_dir(&dir) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.is_file() {
                        let rel = p
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        out.insert(rel, fs::read(&p).unwrap());
                    }
                }
            }
        }
        out
    };
    let bound_tree_before = snapshot_tree(&bound_lib_dir);

    let b_coord_writes = Arc::new(AtomicUsize::new(0));
    let b_coord_writes_hook = Arc::clone(&b_coord_writes);
    backend_b.set_coord_write_hook(Some(Arc::new(move |_path| {
        b_coord_writes_hook.fetch_add(1, Ordering::SeqCst);
        None
    })));

    // 3. Stable ambiguity: make local edits on B (collection + highlight),
    //    trigger sync_now, retry_sync, and another edit — ZERO provider
    //    mutations or pruning may occur, pending work is kept, and Last
    //    Verified does not advance!
    let col = commands::collections::create_collection(
        &core_b,
        "SYN09 Preserved Shelf".into(),
    )
    .unwrap();
    commands::collections::add_book_to_collection(&core_b, col.id.clone(), book_a.id.clone())
        .unwrap();
    let hl = bookmarks::add_highlight(
        &core_b,
        book_a.id.clone(),
        "epubcfi(/6/2!/4/2/1:0,/4/2/1:12)".into(),
        Some("yellow".into()),
        Some("kept while sibling paused".into()),
        Some("kept passage".into()),
    )
    .unwrap();

    let st_amb1 = sync_now_settled(Arc::clone(&core_b)).await;
    assert_eq!(st_amb1.state, "paused_siblings");
    assert_eq!(
        st_amb1.error_code.as_deref(),
        Some("ambiguous_sibling_libraries")
    );
    assert!(st_amb1.recovery.incomplete_run.is_none());
    let conn_amb1 = st_amb1.connected_library.as_ref().unwrap();
    assert!(
        conn_amb1.pending_uploads > 0,
        "local edits must stay pending while sibling pauses outbound writes"
    );
    assert_eq!(conn_amb1.last_verified_sync_at, Some(verified_before));
    assert_eq!(
        core_b.sync_worker.status().sibling_library_ids,
        vec![sibling_id.to_string()]
    );
    let st_amb1_json = serde_json::to_string(&st_amb1).unwrap();
    assert!(
        !st_amb1_json.contains(sibling_id) && !st_amb1_json.contains(&lib_id),
        "redacted status snapshot must not expose library IDs: {st_amb1_json}"
    );

    let st_amb2: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_retry", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_amb2.state, "paused_siblings");
    assert!(st_amb2.recovery.incomplete_run.is_none());
    assert_eq!(
        b_coord_writes.load(Ordering::SeqCst),
        0,
        "stable sibling ambiguity must issue ZERO outbound writes or deletes"
    );
    assert_eq!(
        snapshot_tree(&bound_lib_dir),
        bound_tree_before,
        "bound library tree must have zero mutations or pruning under sibling ambiguity"
    );
    assert_eq!(
        count_manifests(&b_manifests_dir),
        b_manifests_before_sibling,
        "prune-eligible older B manifests must NOT be pruned while sibling exists"
    );

    // 4. Disconnect while paused on siblings: ZERO provider writes/deletes;
    //    local collection + highlight stay intact.
    let st_disc: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b), "library_sync_disconnect", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_disc.state, "off");
    assert!(st_disc.recovery.incomplete_run.is_none());
    assert_eq!(b_coord_writes.load(Ordering::SeqCst), 0);
    assert_eq!(snapshot_tree(&bound_lib_dir), bound_tree_before);
    assert!(commands::collections::list_collections(&core_b)
        .unwrap()
        .iter()
        .any(|c| c.id == col.id));
    assert!(bookmarks::list_highlights(&core_b, book_a.id.clone())
        .unwrap()
        .iter()
        .any(|h| h.id == hl.id));

    // 5. Reconnect while the sibling is STILL present MUST fail closed before
    //    binding, even if a caller explicitly passes `targetLibraryId`, with
    //    ZERO provider writes/deletes and ZERO library IDs exposed!
    let chk_rejoin: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    assert_eq!(chk_rejoin.outcome, "multiple_libraries");
    assert!(chk_rejoin.inspection_handle.is_empty());
    assert!(chk_rejoin.preview.is_none());
    let chk_rejoin_json = serde_json::to_string(&chk_rejoin).unwrap();
    assert!(
        !chk_rejoin_json.contains(sibling_id) && !chk_rejoin_json.contains(&lib_id),
        "ambiguous check result must not expose library IDs: {chk_rejoin_json}"
    );
    assert_eq!(b_coord_writes.load(Ordering::SeqCst), 0);

    let bypass_check_err = dispatch(
        Arc::clone(&core_b),
        "library_sync_check_icloud",
        &json!({ "targetLibraryId": lib_id }).to_string(),
    )
    .await
    .expect_err("explicit targetLibraryId must not bypass ambiguous check");
    assert_eq!(
        bypass_check_err.to_string(),
        "sync_error:ambiguous_sibling_libraries"
    );

    let bypass_prev_err = dispatch(
        Arc::clone(&core_b),
        "library_sync_preview",
        &json!({
            "scenario": "join_existing_v2",
            "targetLibraryId": lib_id,
        })
        .to_string(),
    )
    .await
    .expect_err("explicit targetLibraryId must not bypass ambiguous preview");
    assert_eq!(
        bypass_prev_err.to_string(),
        "sync_error:ambiguous_sibling_libraries"
    );
    assert_eq!(
        b_coord_writes.load(Ordering::SeqCst),
        0,
        "blocked reconnect attempts must perform ZERO outbound writes or pruning"
    );
    assert_eq!(snapshot_tree(&bound_lib_dir), bound_tree_before);
    assert!(
        load_active_destination(&core_b.db).unwrap().is_none(),
        "blocked reconnect must not rebind destination"
    );

    // Temporarily clear the sibling to re-establish Mac B's active binding
    // cleanly (with a staged pending local edit still unconfirmed), then
    // re-inject the older-build sibling to verify active/restart/retry pause!
    fs::remove_dir_all(
        container
            .container_root()
            .join(format!("Documents/v2/libraries/{sibling_id}")),
    )
    .unwrap();
    let chk_clean_rejoin: CheckIcloudResult = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_check_icloud", "{}").await,
    )
    .unwrap();
    assert_eq!(chk_clean_rejoin.outcome, "preview_ready");
    let prev_clean_rejoin = chk_clean_rejoin.preview.expect("clean rejoin preview");
    assert!(prev_clean_rejoin.can_commit);
    assert!(prev_clean_rejoin.requires_upload_consent);
    let _: ConfirmSyncResult = serde_json::from_value(
        dispatch(
            Arc::clone(&core_b),
            "library_sync_confirm",
            &json!({
                "previewHandle": prev_clean_rejoin.preview_handle,
                "acknowledgedDisclosureId": PROVIDER_MANAGED_DISCLOSURE_ID,
            })
            .to_string(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    // Re-inject the sibling while Mac B's rejoin publication is still pending
    // confirmation -> ZERO additional writes or pruning across Retry & restart!
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::write(sibling_dir.join("placeholder.json"), b"{}").unwrap();
    let writes_after_rejoin_stage = b_coord_writes.load(Ordering::SeqCst);
    let bound_tree_after_rejoin_stage = snapshot_tree(&bound_lib_dir);

    // Retry while sibling is present: ZERO writes/pruning and no recovery loop.
    let st_retry_blocked: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch_sync_settled(Arc::clone(&core_b), "library_sync_retry", "{}").await,
    )
    .unwrap();
    assert_eq!(st_retry_blocked.state, "paused_siblings");
    assert!(st_retry_blocked.recovery.incomplete_run.is_none());
    assert_eq!(b_coord_writes.load(Ordering::SeqCst), writes_after_rejoin_stage);
    assert_eq!(snapshot_tree(&bound_lib_dir), bound_tree_after_rejoin_stage);

    // Restart Mac B while sibling is STILL present: boot resume checks read-only,
    // writes ZERO bytes, and lands cleanly on `paused_siblings` with no recovery loop.
    core_b.shutdown();
    let (_hb2, core_b2) = boot_disposable_core(&dir_b);
    core_b2
        .sync_controller
        .inject_test_backend(Arc::clone(&backend_b), Some(false));
    core_b2
        .sync_controller
        .set_test_worker_config(Some(fast_worker_config()));
    core_b2.sync_controller.maybe_resume_confirmed_destination_async();
    let restart_deadline = Instant::now() + Duration::from_secs(10);
    let st_restart_blocked = loop {
        let st: LibrarySyncStatusSnapshot = serde_json::from_value(
            dispatch(Arc::clone(&core_b2), "library_sync_get_status", "{}")
                .await
                .unwrap(),
        )
        .unwrap();
        if st.state == "paused_siblings" {
            break st;
        }
        assert!(
            Instant::now() < restart_deadline,
            "boot resume with sibling did not settle to paused_siblings; last={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(st_restart_blocked.state, "paused_siblings");
    assert!(st_restart_blocked.recovery.incomplete_run.is_none());
    assert_eq!(b_coord_writes.load(Ordering::SeqCst), writes_after_rejoin_stage);
    assert_eq!(snapshot_tree(&bound_lib_dir), bound_tree_after_rejoin_stage);

    // 6. Remove ONLY the sibling folder and recover via Retry (in manual
    //    upload confirmation mode on SharedSimulatedIcloudContainer, Retry
    //    stages the preserved edits, we confirm the staged uploads, and the
    //    follow-up Retry/flush completes the run, prunes older manifests,
    //    strictly advances Last Verified, and converges onto Mac A).
    tokio::time::sleep(Duration::from_millis(15)).await;
    fs::remove_dir_all(
        container
            .container_root()
            .join(format!("Documents/v2/libraries/{sibling_id}")),
    )
    .unwrap();
    let _ = dispatch(Arc::clone(&core_b2), "library_sync_retry", "{}")
        .await
        .unwrap();
    container.confirm_all_staged_uploads();
    let _ = dispatch(Arc::clone(&core_b2), "library_sync_retry", "{}")
        .await
        .unwrap();
    container.confirm_all_staged_uploads();
    publish_and_confirm_all(&core_b2, &container);

    let st_recovered: LibrarySyncStatusSnapshot = serde_json::from_value(
        dispatch(Arc::clone(&core_b2), "library_sync_get_status", "{}")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_recovered.state, "up_to_date");
    assert!(st_recovered.recovery.incomplete_run.is_none());
    let conn_rec = st_recovered.connected_library.as_ref().unwrap();
    assert_eq!(conn_rec.pending_uploads, 0);
    assert!(core_b2.sync_worker.status().sibling_library_ids.is_empty());
    assert!(
        conn_rec.last_verified_sync_at.unwrap_or(0) > verified_before,
        "Last Verified must strictly advance once ambiguity clears ({:?} vs {verified_before})",
        conn_rec.last_verified_sync_at
    );
    assert!(
        b_coord_writes.load(Ordering::SeqCst) > 0,
        "preserved local edits must publish once ambiguity clears"
    );
    assert!(
        count_manifests(&b_manifests_dir) <= crate::sync::reconcile::RETAINED_CONFIRMED_GENERATIONS,
        "previously blocked prune-eligible B manifests must prune cleanly once ambiguity clears (got {})",
        count_manifests(&b_manifests_dir)
    );

    // Mac A receives Mac B's preserved collection and highlight!
    publish_and_confirm_all(&core_a, &container);
    assert!(commands::collections::list_collections(&core_a)
        .unwrap()
        .iter()
        .any(|c| c.id == col.id && c.name == "SYN09 Preserved Shelf"));
    assert!(bookmarks::list_highlights(&core_a, book_a.id.clone())
        .unwrap()
        .iter()
        .any(|h| h.id == hl.id && h.note.as_deref() == Some("kept while sibling paused")));

    backend_b.set_coord_write_hook(None);
    core_a.shutdown();
    core_b2.shutdown();
}

// =============================================================================
// 9. SYN-09 Data Safety: Changing Sibling Listing During Commit/Resume,
//    Incomplete Sibling Discovery, `remote_publish_attempted`, &
//    No-Baseline-Before-Writer Invariant
// =============================================================================

#[test]
fn m6_syn09_changing_sibling_listing_incomplete_discovery_and_no_baseline_before_writer() {
    use crate::sync::icloud::{resolve_icloud_container, IcloudSystemBackend};
    use crate::sync::publish::{
        ConfirmationStatus, DestinationKey, ObjectMeta, ObjectSummary, ProviderResult, PutOutcome,
        SyncObjectProvider,
    };
    use crate::sync::recovery::{
        commit_recovery, preview_recovery, resume_recovery_cancellable, AccountIdentityObserver,
        CancellationToken, DefaultSpaceProvider, LegacyBookRow, LegacySnapshot,
        LegacySnapshotState, PreviewRequest, RecoveryConfirmation, RecoveryJournal,
        RecoveryRunPhase, RecoveryScenario, SimulatedLegacySource,
    };

    struct StaticAccountObserver(&'static str);
    impl AccountIdentityObserver for StaticAccountObserver {
        fn current_account_id(
            &self,
            _provider: &str,
        ) -> crate::sync::recovery::RecoveryResult<Option<String>> {
            Ok(Some(self.0.to_string()))
        }
    }
    let acct_obs = StaticAccountObserver("acct-chg");

    struct ChangingDiscoveryProvider<P> {
        inner: P,
        sibling_responses: Mutex<std::collections::VecDeque<Vec<LibraryId>>>,
        unresolved_reason: Mutex<Option<String>>,
        /// Optional unresolved reason armed AFTER a specific number of
        /// `discover_sibling_libraries` calls (so commit's internal preview
        /// recheck passes while the pre-publish sibling check sees an
        /// incomplete empty sibling listing!).
        arm_unresolved_on_sibling_call: AtomicUsize,
        sibling_call_count: AtomicUsize,
        put_calls: Arc<AtomicUsize>,
        delete_calls: Arc<AtomicUsize>,
    }

    impl<P: SyncObjectProvider> SyncObjectProvider for ChangingDiscoveryProvider<P> {
        fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
            self.put_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.put_immutable(key, bytes)
        }
        fn put_immutable_file(
            &mut self,
            key: &ObjectKey,
            path: &Path,
            expected: &ObjectMeta,
        ) -> ProviderResult<PutOutcome> {
            self.put_calls.fetch_add(1, Ordering::SeqCst);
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
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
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
            self.unresolved_reason
                .lock()
                .unwrap()
                .clone()
                .or_else(|| self.inner.unresolved_discovery_reason(library_prefix))
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            let call_num = self.sibling_call_count.fetch_add(1, Ordering::SeqCst) + 1;
            let arm_at = self.arm_unresolved_on_sibling_call.load(Ordering::SeqCst);
            if arm_at > 0 && call_num >= arm_at {
                *self.unresolved_reason.lock().unwrap() =
                    Some("incomplete_sibling_listing".into());
            }
            if let Some(next) = self.sibling_responses.lock().unwrap().pop_front() {
                return Ok(next);
            }
            self.inner.discover_sibling_libraries()
        }
        fn validate_runtime_and_protection_mode(
            &self,
            protection_mode: ProtectionMode,
            runtime_mode: PublicationRuntimeMode,
        ) -> ProviderResult<()> {
            self.inner
                .validate_runtime_and_protection_mode(protection_mode, runtime_mode)
        }
        fn set_external_cancellation_flag(
            &self,
            flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        ) {
            self.inner.set_external_cancellation_flag(flag);
        }
    }

    let tmp = TempDir::new().unwrap();
    let container = SharedSimulatedIcloudContainer::new(tmp.path().join("c-chg")).unwrap();
    let tok = SimulatedAccountToken::new("acct-chg", 1);
    let backend = container.device_backend(Some(tok.clone()));
    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let resolved =
        resolve_icloud_container(backend.as_ref(), false, &consent, Duration::from_secs(2))
            .unwrap();
    let bound = backend.current_account_token().unwrap().unwrap();

    // Case A: Legacy migration (`will_publish_new_baseline = true`) where the
    // sibling appears on the first scan in `commit_recovery` / `resume_recovery`
    // and vanishes before the inner `reconcile` scan. MUST carry the sibling
    // pause through the entire attempt, write ZERO baseline/writer objects
    // (no-baseline-before-writer invariant!), keep `remote_publish_attempted = false`,
    // and NEVER advance `last_verified_sync_at`!
    let lib_mig = LibraryId::parse("lib-chg-mig").unwrap();
    let sib_id = LibraryId::parse("lib-chg-vanish").unwrap();
    let dest_mig = DestinationKey::new("icloud", "acct-chg", lib_mig.clone()).unwrap();
    let db_mig = Db::init(&tmp.path().join("db-mig")).unwrap();
    let epub = make_valid_epub_bytes("Legacy Vanishing Sibling", "Author", false);
    let mut legacy_src = SimulatedLegacySource::new("legacy-vanish-src");
    legacy_src
        .insert_bytes("books/legacy-b1.epub", epub)
        .unwrap();
    let mut snap_state = LegacySnapshotState::default();
    snap_state.books.insert(
        "legacy-b1".to_string(),
        LegacyBookRow {
            title: "Legacy Vanishing Sibling".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/legacy-b1.epub".to_string(),
            genre: None,
            pages: Some(100),
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 25,
            current_cfi: Some("epubcfi(/6/2!/4/2)".to_string()),
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-legacy".to_string(),
            cover_data: None,
        },
    );
    legacy_src
        .insert_snapshot(
            "dev-legacy",
            &LegacySnapshot {
                v: 1,
                id: "snap-legacy-1".to_string(),
                device: "dev-legacy".to_string(),
                generated_at: 2_000,
                truncated_before: None,
                state: snap_state,
            },
        )
        .unwrap();

    let req_mig = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest_mig.clone()),
        observed_account_id: Some("acct-chg".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let base_prov_mig = IcloudProvider::new(
        Arc::clone(&backend),
        resolved.clone(),
        lib_mig.clone(),
        Arc::clone(&bound),
        tmp.path().join("stage-mig"),
        IcloudProviderConfig::default(),
    )
    .unwrap();
    let prev_mig =
        preview_recovery(&db_mig, &req_mig, Some(&legacy_src), Some(&base_prov_mig)).unwrap();
    assert!(prev_mig.can_commit);
    assert!(prev_mig.will_publish_new_baseline);

    let puts = Arc::new(AtomicUsize::new(0));
    let deletes = Arc::new(AtomicUsize::new(0));
    let mut vanishing_prov = ChangingDiscoveryProvider {
        inner: base_prov_mig,
        // Call 1 = commit's pre-staging preview recheck (empty);
        // Call 2 = commit's post-staging recheck (empty);
        // Call 3 = executor pre-publish check (sees `sib_id`!);
        // Call 4 = inner reconcile scan (sibling vanished -> empty!).
        sibling_responses: Mutex::new(std::collections::VecDeque::from(vec![
            vec![],
            vec![],
            vec![sib_id.clone()],
            vec![],
        ])),
        unresolved_reason: Mutex::new(None),
        arm_unresolved_on_sibling_call: AtomicUsize::new(0),
        sibling_call_count: AtomicUsize::new(0),
        put_calls: Arc::clone(&puts),
        delete_calls: Arc::clone(&deletes),
    };

    let commit_rep = commit_recovery(
        &db_mig,
        &RecoveryConfirmation {
            request: req_mig,
            expected_preview_fingerprint: prev_mig.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(10_000),
        },
        Some(&legacy_src),
        Some(&mut vanishing_prov),
        Some(&acct_obs),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(commit_rep.phase, RecoveryRunPhase::Publishing);
    assert!(commit_rep.awaiting_remote_confirmation);
    assert_eq!(puts.load(Ordering::SeqCst), 0, "zero baseline or writer PUTs allowed");
    assert_eq!(deletes.load(Ordering::SeqCst), 0, "zero deletes allowed");
    let rec_c = commit_rep
        .reconcile_report
        .as_ref()
        .expect("reconcile report present");
    assert_eq!(rec_c.sibling_libraries, vec![sib_id.clone()]);
    assert!(!rec_c.verified_complete);
    assert!(rec_c.last_verified_sync_at.is_none());

    let journal_path = db_mig
        .data_dir
        .join(".sync-recovery/runs")
        .join(&commit_rep.run_id)
        .join("journal.json");
    let journal_after_commit: RecoveryJournal =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert!(
        !journal_after_commit.remote_publish_attempted,
        "remote_publish_attempted must remain false when siblings blocked before any write"
    );

    // Same vanishing-sibling race during `resume_recovery_cancellable`:
    *vanishing_prov.sibling_responses.lock().unwrap() =
        std::collections::VecDeque::from(vec![vec![sib_id.clone()], vec![]]);
    let resume_rep = resume_recovery_cancellable(
        &db_mig,
        &commit_rep.run_id,
        Some(&mut vanishing_prov),
        PublicationRuntimeMode::Production,
        Some("acct-chg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(resume_rep.final_phase, RecoveryRunPhase::Publishing);
    assert!(!resume_rep.baseline_confirmed);
    assert_eq!(puts.load(Ordering::SeqCst), 0, "resume with vanishing sibling must still write 0 PUTs");
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
    let rec_r = resume_rep
        .reconcile_report
        .as_ref()
        .expect("resume reconcile report");
    assert_eq!(rec_r.sibling_libraries, vec![sib_id.clone()]);
    assert!(!rec_r.verified_complete);
    assert!(rec_r.last_verified_sync_at.is_none());
    let journal_after_resume: RecoveryJournal =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert!(!journal_after_resume.remote_publish_attempted);

    // Incomplete sibling listing (`Ok([])` + `unresolved_discovery_reason`
    // armed specifically by `discover_sibling_libraries()` AFTER
    // `verify_remote_safe_before_publish` completes) during
    // `resume_recovery_cancellable` MUST fail closed BEFORE baseline PUT and
    // keep `remote_publish_attempted = false`!
    *vanishing_prov.sibling_responses.lock().unwrap() =
        std::collections::VecDeque::from(vec![vec![]]);
    *vanishing_prov.unresolved_reason.lock().unwrap() = None;
    let next_sib_call = vanishing_prov.sibling_call_count.load(Ordering::SeqCst) + 1;
    vanishing_prov
        .arm_unresolved_on_sibling_call
        .store(next_sib_call, Ordering::SeqCst);
    let inc_resume_err = resume_recovery_cancellable(
        &db_mig,
        &commit_rep.run_id,
        Some(&mut vanishing_prov),
        PublicationRuntimeMode::Production,
        Some("acct-chg"),
        None,
        None,
    )
    .unwrap_err();
    assert!(
        inc_resume_err.to_string().contains("incomplete_discovery"),
        "incomplete sibling listing must fail closed before baseline PUT, got {inc_resume_err:?}"
    );
    assert_eq!(puts.load(Ordering::SeqCst), 0);
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
    let journal_after_inc: RecoveryJournal =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert!(!journal_after_inc.remote_publish_attempted);

    // Case B: Empty-destination (`remote_writer_ids.is_empty()`) commit with
    // empty incomplete sibling listing (`Ok([])` + `incomplete_sibling_listing`)
    // MUST fail closed with zero PUTs and `remote_publish_attempted = false`!
    let lib_empty = LibraryId::parse("lib-chg-empty").unwrap();
    let dest_empty = DestinationKey::new("icloud", "acct-chg", lib_empty.clone()).unwrap();
    let db_empty = Db::init(&tmp.path().join("db-empty")).unwrap();
    let empty_req = PreviewRequest {
        scenario: RecoveryScenario::EmptyDestination,
        destination: Some(dest_empty),
        observed_account_id: Some("acct-chg".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let base_prov_empty = IcloudProvider::new(
        Arc::clone(&backend),
        resolved,
        lib_empty,
        bound,
        tmp.path().join("stage-empty"),
        IcloudProviderConfig::default(),
    )
    .unwrap();
    let prev_empty =
        preview_recovery(&db_empty, &empty_req, None, Some(&base_prov_empty)).unwrap();
    assert!(prev_empty.can_commit);

    let puts_e = Arc::new(AtomicUsize::new(0));
    let deletes_e = Arc::new(AtomicUsize::new(0));
    let mut inc_empty_prov = ChangingDiscoveryProvider {
        inner: base_prov_empty,
        sibling_responses: Mutex::new(std::collections::VecDeque::from(vec![
            vec![],
            vec![],
            vec![],
        ])),
        unresolved_reason: Mutex::new(None),
        // Call 1 & 2 = commit's pre-staging and post-staging preview rechecks
        // (complete); Call 3 = executor pre-publish sibling discovery returns
        // Ok([]) with `incomplete_sibling_listing` armed!
        arm_unresolved_on_sibling_call: AtomicUsize::new(3),
        sibling_call_count: AtomicUsize::new(0),
        put_calls: Arc::clone(&puts_e),
        delete_calls: Arc::clone(&deletes_e),
    };
    let err_empty = commit_recovery(
        &db_empty,
        &RecoveryConfirmation {
            request: empty_req,
            expected_preview_fingerprint: prev_empty.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(20_000),
        },
        None,
        Some(&mut inc_empty_prov),
        Some(&acct_obs),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_empty.to_string().contains("incomplete_discovery"),
        "incomplete discovery on empty destination must fail closed, got {err_empty:?}"
    );
    assert_eq!(puts_e.load(Ordering::SeqCst), 0);
    assert_eq!(deletes_e.load(Ordering::SeqCst), 0);
    let empty_runs = crate::sync::recovery::load_recovery_runs(&db_empty).unwrap();
    assert_eq!(empty_runs.len(), 1);
    let empty_journal_path = db_empty
        .data_dir
        .join(".sync-recovery/runs")
        .join(&empty_runs[0].run_id)
        .join("journal.json");
    let empty_journal: RecoveryJournal =
        serde_json::from_slice(&fs::read(&empty_journal_path).unwrap()).unwrap();
    assert!(
        !empty_journal.remote_publish_attempted,
        "remote_publish_attempted must stay false when incomplete discovery blocks empty-destination commit"
    );

    // Case C: Late incomplete listing / placeholder recorded DURING
    // `prune_local_writer_history` (after clean receive/publish) MUST still
    // prevent `verified_complete` and `last_verified_sync_at` from advancing!
    let lib_prune = LibraryId::parse("lib-chg-prune").unwrap();
    let (_hp, core_p) = boot_disposable_core(&tmp.path().join("dev-prune-late"));
    capture_initial_library(&core_p.db).unwrap();
    let (tok_p, bound_p, resolved_p) = bind_icloud_destination(
        &core_p.db,
        &core_p.secrets,
        backend.as_ref(),
        false,
        &consent,
        lib_prune.clone(),
    )
    .unwrap();
    let epub_p = tmp.path().join("late-prune.epub");
    fs::write(
        &epub_p,
        make_valid_epub_bytes("Late Prune Discovery", "Author", false),
    )
    .unwrap();
    let book_p =
        commands::books::import_book(&core_p, epub_p.to_string_lossy().into_owned()).unwrap();

    backend.set_authoritative_for_pruning(false);
    let mut base_prov_p = IcloudProvider::new(
        Arc::clone(&backend),
        resolved_p,
        lib_prune,
        bound_p,
        tmp.path().join("stage-prune"),
        IcloudProviderConfig::default(),
    )
    .unwrap();
    for (idx, pct) in [10, 20, 30, 40, 50].into_iter().enumerate() {
        let ts = 30_000 + (idx as i64) * 2_000;
        commands::books::update_reading_progress(
            &core_p,
            book_p.id.clone(),
            pct,
            Some(format!("epubcfi(/6/2!/4/{pct})")),
            false,
        )
        .unwrap();
        let _ = reconcile(
            &core_p.db,
            &tok_p,
            PublicationRuntimeMode::Production,
            &mut base_prov_p,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some(tok_p.destination.account_id.clone()),
                now_ms: Some(ts),
                ..Default::default()
            },
        )
        .unwrap();
        container.confirm_all_staged_uploads();
        let done = reconcile(
            &core_p.db,
            &tok_p,
            PublicationRuntimeMode::Production,
            &mut base_prov_p,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some(tok_p.destination.account_id.clone()),
                now_ms: Some(ts + 500),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            done.verified_complete,
            "non-authoritative prune skip alone must still permit verified_complete"
        );
    }

    // Re-enable pruning authority and advance one more generation so Step 6b
    // enters `prune_local_writer_history`, where `list_prefix` fails and
    // records an incomplete discovery issue AFTER receive/publish were clean!
    let prev_verified_p: Option<i64> = core_p
        .db
        .reader()
        .query_row(
            "SELECT last_verified_sync_at FROM sync_reconcile_state LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    backend.set_authoritative_for_pruning(true);

    struct PruneListIssueProvider {
        inner: IcloudProvider<crate::sync::icloud::simulated_backend::InjectedIcloudBackend>,
        late_issue: Mutex<Option<String>>,
        fail_on_writer_prefix: String,
    }
    impl SyncObjectProvider for PruneListIssueProvider {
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
            if prefix == self.fail_on_writer_prefix {
                *self.late_issue.lock().unwrap() = Some("prune_incomplete_listing".into());
                return Err(crate::sync::publish::ProviderError::Transient {
                    key: Box::new(ObjectKey::blob(
                        self.inner.library_id().clone(),
                        Sha256Digest::from_bytes(&[]),
                    )),
                    reason: "prune_incomplete_listing".into(),
                });
            }
            self.inner.list_prefix(prefix)
        }
        fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
            self.inner.delete(key)
        }
        fn verify_complete_writer_manifest_coverage(
            &self,
            writer_prefix: &str,
            visible_confirmed_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
            accounted_staged_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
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
            self.late_issue
                .lock()
                .unwrap()
                .clone()
                .or_else(|| self.inner.unresolved_discovery_reason(library_prefix))
        }
        fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
            self.inner.discover_sibling_libraries()
        }
        fn validate_runtime_and_protection_mode(
            &self,
            protection_mode: ProtectionMode,
            runtime_mode: PublicationRuntimeMode,
        ) -> ProviderResult<()> {
            self.inner
                .validate_runtime_and_protection_mode(protection_mode, runtime_mode)
        }
        fn set_external_cancellation_flag(
            &self,
            flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        ) {
            self.inner.set_external_cancellation_flag(flag);
        }
    }

    let writer_p = load_local_state(&core_p.db).unwrap().writer_id;
    let writer_prefix = format!(
        "v2/libraries/{}/writers/{}/",
        tok_p.destination.library_id.as_str(),
        writer_p
    );
    let mut prune_issue_prov = PruneListIssueProvider {
        inner: base_prov_p,
        late_issue: Mutex::new(None),
        fail_on_writer_prefix: writer_prefix,
    };
    let late_rep = reconcile(
        &core_p.db,
        &tok_p,
        PublicationRuntimeMode::Production,
        &mut prune_issue_prov,
        ReconcileTrigger::Periodic,
        &ReconcileOptions {
            observed_account_id: Some(tok_p.destination.account_id.clone()),
            now_ms: Some(90_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        matches!(
            late_rep.prune,
            crate::sync::reconcile::PruneOutcome::SkippedUnsafe { .. }
        ),
        "prune listing error must skip unsafe pruning, got {:?}",
        late_rep.prune
    );
    assert_eq!(
        late_rep.unresolved_discovery_reason.as_deref(),
        Some("prune_incomplete_listing"),
        "reconcile must re-read provider discovery flags AFTER pruning"
    );
    assert!(
        !late_rep.verified_complete,
        "late incomplete listing recorded during pruning must block verified_complete"
    );
    assert_eq!(
        late_rep.last_verified_sync_at, prev_verified_p,
        "Last Verified must NOT advance after a late prune-time incomplete listing"
    );
    core_p.shutdown();
}
