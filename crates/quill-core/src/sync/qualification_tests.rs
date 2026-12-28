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
use crate::sync::publish::PublicationRuntimeMode;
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
    let local_dir = appdata.join("com.wycstudios.quill-dev");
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
        ("library_sync_sync_now", "{}"),
        ("library_sync_disconnect", "{}"),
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
