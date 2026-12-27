//! Offline integration tests and 359-book transfer benchmark for M3c
//! reconciliation, receive, binary installation, local repair, and safe
//! local-writer pruning (#370 M3c).
//!
//! All tests run strictly offline over real temporary SQLite databases,
//! independent writer identities, synthetic EPUB/PDF/cover bytes, and
//! `SimulatedProvider` — zero real profiles, zero iCloud, zero network.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tempfile::TempDir;
use uuid::Uuid;

use crate::commands::{bookmarks, books, chats, collections, vocab};
use crate::db::Db;
use crate::sync::blob::{book_media_type, content_ref_from_bytes, cover_ref_from_bytes};
use crate::sync::capture::{
    capture_initial_library, keep_book, list_dirty_revisions, load_replica_state,
    resolve_highlight_note, resolve_reading_position, with_synced_tx, BookCreateInput,
};
use crate::sync::format::{
    ChunkKind, FormatError, LibraryId, ObjectKey, ProtectionMode, Sha256Digest,
};
use crate::sync::identity::{install_token_path, load_local_state, CaptureState};
use crate::sync::merge::{
    BookFormat, ReadingPosition, ReadingStatus, WriterId,
};
use crate::sync::publish::{
    bind_destination, disconnect_destination, handle_account_change, load_destination,
    load_destination_writer, load_staged_generation_summary, publish_cycle,
    resume_destination_if_account_matches, stage_or_resume_local, upload_staged_to_provider,
    BindingToken, DestinationKey, DestinationStatus, DurablePublishError, ObjectMeta,
    ObjectSummary, ProviderError, ProviderMetrics, PublishCycleOutcome, PublishError,
    PublicationRuntimeMode, SimulatedProvider, SyncObjectProvider,
};
use crate::sync::reconcile::{
    cancel_download, deliver_remote_notification, load_download_queue, load_reconcile_state,
    load_writer_receive_states, prune_local_writer_history, reconcile, reconcile_with_hooks,
    repair_local_integrity, retry_download, AssetKind, DownloadStatus, InstallBoundary,
    PruneOutcome, ReconcileError, ReconcileOptions, ReconcileTrigger,
};

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Minimal valid 1x1 PNG cover bytes with customizable pixel RGB so distinct
/// books can have unique verified cover digests.
fn make_png_cover(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut append_chunk = |kind: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        png.extend_from_slice(&crc_input);
        png.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    };

    // IHDR: 1x1, 8-bit RGB, compression=0, filter=0, interlace=0
    append_chunk(
        b"IHDR",
        &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
    );

    // Uncompressed zlib block wrapping 4-byte raw scanline [0, r, g, b].
    let raw = [0u8, r, g, b];
    let adler = {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for byte in raw {
            s1 = (s1 + u32::from(byte)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
    };
    let mut zlib = Vec::with_capacity(15);
    zlib.extend_from_slice(&[0x78, 0x01, 0x01, 0x04, 0x00, 0xFB, 0xFF]);
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());
    append_chunk(b"IDAT", &zlib);
    append_chunk(b"IEND", &[]);
    png
}

/// Write a minimal valid EPUB with an optional embedded unique PNG cover.
fn write_fixture_epub(
    path: &Path,
    title: &str,
    author: &str,
    body_tag: &str,
    cover_rgb: Option<(u8, u8, u8)>,
) {
    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let cover_meta = if cover_rgb.is_some() {
        r#"<meta name="cover" content="cover-img"/>"#
    } else {
        ""
    };
    let cover_manifest = if cover_rgb.is_some() {
        r#"<item id="cover-img" href="cover.png" media-type="image/png"/>"#
    } else {
        ""
    };
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="uid">urn:uuid:fixture-{title}-{body_tag}</dc:identifier>
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
    <dc:description>Description for {title}</dc:description>
    {cover_meta}
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    {cover_manifest}
  </manifest>
  <spine toc="ncx">
    <itemref idref="ch1"/>
  </spine>
</package>"#
    );
    let ch1 = format!(
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>{body_tag}</p></body></html>"
    );
    let ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap><navPoint id="n1" playOrder="1"><navLabel><text>Ch 1</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap>
</ncx>"#;
    let cover_bytes = cover_rgb.map(|(r, g, b)| make_png_cover(r, g, b));

    let mut entries: Vec<(&str, &[u8])> = vec![
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container_xml),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes()),
        ("OEBPS/toc.ncx", ncx),
    ];
    if let Some(ref cover) = cover_bytes {
        entries.push(("OEBPS/cover.png", cover.as_slice()));
    }

    let mut buf = Vec::new();
    let mut central = Vec::new();
    for (name, data) in &entries {
        let name_bytes = name.as_bytes();
        let offset = buf.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;

        buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(name_bytes);
        buf.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = buf.len() as u32;
    let central_size = central.len() as u32;
    buf.extend_from_slice(&central);

    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&central_size.to_le_bytes());
    buf.extend_from_slice(&central_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());

    fs::write(path, &buf).unwrap();
}

fn write_fixture_pdf(path: &Path, title: &str) {
    let content = format!(
        "%PDF-1.4\n\
         1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
         2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
         3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj\n\
         4 0 obj << /Title ({title}) >> endobj\n\
         xref\n0 5\n\
         0000000000 65535 f \n\
         0000000009 00000 n \n\
         0000000058 00000 n \n\
         0000000115 00000 n \n\
         0000000188 00000 n \n\
         trailer << /Size 5 /Root 1 0 R /Info 4 0 R >>\n\
         startxref\n240\n%%EOF\n"
    );
    fs::write(path, content.as_bytes()).unwrap();
}

fn test_dest(account: &str, lib: &str) -> DestinationKey {
    DestinationKey::new("simulator", account, LibraryId::parse(lib).unwrap()).unwrap()
}

fn init_bound_replica(dest: &DestinationKey) -> (TempDir, Db, BindingToken) {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();
    let token = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    (dir, db, token)
}

/// Helper: run reconcile -> confirm all staged objects on provider -> run
/// reconcile again so publication confirms and prunes cleanly.
fn sync_and_confirm(
    db: &Db,
    token: &BindingToken,
    provider: &mut SimulatedProvider,
    trigger: ReconcileTrigger,
    opts: &ReconcileOptions,
) -> super::ReconcileReport {
    let r1 = reconcile(
        db,
        token,
        PublicationRuntimeMode::OfflineSimulator,
        provider,
        trigger,
        opts,
    )
    .unwrap();
    if provider.confirm_all_staged().unwrap() > 0 {
        reconcile(
            db,
            token,
            PublicationRuntimeMode::OfflineSimulator,
            provider,
            trigger,
            opts,
        )
        .unwrap()
    } else {
        r1
    }
}

fn checkpoint_and_drop(db: Db) {
    {
        let conn = db.conn.lock().unwrap();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    drop(db);
}

fn copy_dir_recursive(src: &Path, dst: &Path, include_install_token: bool) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !include_install_token && name_str == ".sync-install-token" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path, include_install_token);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

fn verify_visible_libraries_match(db_a: &Db, db_b: &Db) {
    let state_a = load_replica_state(db_a).unwrap();
    let state_b = load_replica_state(db_b).unwrap();
    assert_eq!(state_a, state_b, "durable CRDT ReplicaState must converge identically");

    let proj = state_a.project();
    let books_a = books::query_books(db_a, None, None, None, None, 1000).unwrap();
    let books_b = books::query_books(db_b, None, None, None, None, 1000).unwrap();
    assert_eq!(books_a.total, proj.books.len());
    assert_eq!(books_b.total, proj.books.len());

    for book_id in proj.books.keys() {
        let ba = books::query_book(db_a, book_id).unwrap();
        let bb = books::query_book(db_b, book_id).unwrap();
        assert_eq!(ba.title, bb.title);
        assert_eq!(ba.author, bb.author);
        assert_eq!(ba.description, bb.description);
        assert_eq!(ba.genre, bb.genre);
        assert_eq!(ba.format, bb.format);
        assert_eq!(ba.status, bb.status);
        assert_eq!(ba.progress, bb.progress);
        assert_eq!(ba.current_cfi, bb.current_cfi);
        assert_eq!(ba.cover_data, bb.cover_data);

        let bytes_a = fs::read(db_a.resolve_path(&ba.file_path)).unwrap();
        let bytes_b = fs::read(db_b.resolve_path(&bb.file_path)).unwrap();
        assert_eq!(bytes_a, bytes_b, "installed book bytes must match for {book_id}");

        let hl_a = bookmarks::query_highlights(db_a, book_id).unwrap();
        let hl_b = bookmarks::query_highlights(db_b, book_id).unwrap();
        assert_eq!(hl_a.len(), hl_b.len());
        for (ha, hb) in hl_a.iter().zip(&hl_b) {
            assert_eq!(ha.id, hb.id);
            assert_eq!(ha.color, hb.color);
            assert_eq!(ha.note, hb.note);
            assert_eq!(ha.cfi_range, hb.cfi_range);
        }

        let bm_a = bookmarks::query_bookmarks(db_a, book_id).unwrap();
        let bm_b = bookmarks::query_bookmarks(db_b, book_id).unwrap();
        assert_eq!(bm_a.len(), bm_b.len());

        let vw_a = vocab::query_vocab_words(db_a, book_id).unwrap();
        let vw_b = vocab::query_vocab_words(db_b, book_id).unwrap();
        assert_eq!(vw_a.len(), vw_b.len());
        for (va, vb) in vw_a.iter().zip(&vw_b) {
            assert_eq!(va.id, vb.id);
            assert_eq!(va.mastery, vb.mastery);
            assert_eq!(va.review_count, vb.review_count);
            assert_eq!(va.next_review_at, vb.next_review_at);
        }

        let ch_a = chats::query_chats(db_a, book_id).unwrap();
        let ch_b = chats::query_chats(db_b, book_id).unwrap();
        assert_eq!(ch_a.len(), ch_b.len());
        let all_a = chats::query_all_chats(db_a, None, Some(book_id), None, 100).unwrap();
        let all_b = chats::query_all_chats(db_b, None, Some(book_id), None, 100).unwrap();
        for (ca, cb) in ch_a.iter().zip(&ch_b) {
            assert_eq!(ca.id, cb.id);
            assert_eq!(ca.title, cb.title);
            assert_eq!(ca.pinned, cb.pinned);
            let ma = chats::query_chat_messages(db_a, &ca.id).unwrap();
            let mb = chats::query_chat_messages(db_b, &cb.id).unwrap();
            let ids_a: Vec<&str> = ma.iter().map(|m| m.id.as_str()).collect();
            let ids_b: Vec<&str> = mb.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids_a, ids_b, "ordered chat message IDs must match for {}", ca.id);
            let prev_a = all_a
                .chats
                .iter()
                .find(|c| c.id == ca.id)
                .and_then(|c| c.last_message.as_deref());
            let prev_b = all_b
                .chats
                .iter()
                .find(|c| c.id == cb.id)
                .and_then(|c| c.last_message.as_deref());
            assert_eq!(prev_a, prev_b, "chat preview last_message must match for {}", ca.id);
        }
    }

    let cols_a = collections::query_collections(db_a).unwrap();
    let cols_b = collections::query_collections(db_b).unwrap();
    assert_eq!(cols_a.len(), cols_b.len());
    for (ca, cb) in cols_a.iter().zip(&cols_b) {
        assert_eq!(ca.id, cb.id);
        assert_eq!(ca.name, cb.name);
        assert_eq!(ca.sort_order, cb.sort_order);
        assert_eq!(ca.book_count, cb.book_count);
    }
}

// =============================================================================
// 1. Migration 017 upgrade, default-inactive, schema guard & production guard
// =============================================================================

#[test]
fn migration_017_upgrades_fresh_and_populated_v16_and_enforces_production_guard() {
    // Fresh DB -> v17, default-inactive, zero .sync-downloads or .sync-staging.
    let fresh_dir = TempDir::new().unwrap();
    let fresh_db = Db::init(fresh_dir.path()).unwrap();
    assert_eq!(fresh_db.schema_version(), 18);
    assert_eq!(load_local_state(&fresh_db).unwrap().capture_state, CaptureState::Inactive);
    assert!(!fresh_dir.path().join(".sync-downloads").exists());
    assert!(!fresh_dir.path().join(".sync-staging").exists());

    // Populated v16 DB upgrades atomically to v17 preserving all M3a + M3b + legacy rows.
    let pop_dir = TempDir::new().unwrap();
    fs::create_dir_all(pop_dir.path().join("books")).unwrap();
    let pop_db_path = pop_dir.path().join("quill.db");
    let preserved_writer = WriterId::from_uuid(Uuid::new_v4());
    let preserved_token = Uuid::new_v4().hyphenated().to_string();
    let dest = test_dest("acct-v16", "lib-v16");
    {
        let conn = Connection::open(&pop_db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        Db::run_migrations_up_to(&conn, 16).unwrap();
        let ts = 1_700_000_000_000i64;
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
             VALUES ('b-v16', 'V16 Book', 'Author', 'books/b-v16.epub', 'epub', 'reading', 30, ?1, ?1)",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_local_state
               (id, writer_id, counter, revision_seq, install_token, capture_state, writer_generation, updated_at)
             VALUES (1, ?1, 4, 4, ?2, 'active', 1, ?3)",
            params![preserved_writer.to_string(), preserved_token, ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_destinations
               (provider, account_id, library_id, binding_epoch, status, is_active, protection_mode, updated_at)
             VALUES (?1, ?2, ?3, 1, 'active', 1, 'unencrypted_test_draft', ?4)",
            params![dest.provider, dest.account_id, dest.library_id.as_str(), ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _pending_publish (id, ts, body_json, created_at)
             VALUES ('legacy-v16', ?1, '{\"preserved\":true}', ?1)",
            params![ts],
        )
        .unwrap();
        fs::write(install_token_path(pop_dir.path()), format!("{preserved_token}\n")).unwrap();
    }

    // Pre-upgrade v16 DB opened read-write fails closed on M3c APIs.
    {
        let rw_v16 = Db::open_readwrite(&pop_db_path).unwrap();
        assert_eq!(rw_v16.schema_version(), 16);
        let token = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        let mut provider = SimulatedProvider::new();
        let err = reconcile(
            &rw_v16,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            ReconcileTrigger::Launch,
            &ReconcileOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ReconcileError::SchemaNotReady {
                actual: 16,
                expected: 17
            }
        ));
    }

    // Upgrade via Db::init -> v17, preserving all rows.
    let upgraded = Db::init(pop_dir.path()).unwrap();
    assert_eq!(upgraded.schema_version(), 18);
    assert_eq!(load_local_state(&upgraded).unwrap().writer_id, preserved_writer);
    assert!(load_destination(&upgraded, &dest).unwrap().unwrap().is_active);
    assert!(load_reconcile_state(&upgraded, &dest).unwrap().is_none());
    assert!(load_download_queue(&upgraded, &dest).unwrap().is_empty());

    // Production runtime rejects draft protection mode fail-closed across M3c entry points.
    let token = BindingToken {
        destination: dest,
        binding_epoch: 1,
    };
    let mut provider = SimulatedProvider::new();
    let prod_err = reconcile(
        &upgraded,
        &token,
        PublicationRuntimeMode::Production,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        prod_err,
        ReconcileError::Publish(DurablePublishError::Publish(
            PublishError::DraftProtectionModeRejectedOutsideSimulator
        ))
    ));
    let notif_err = deliver_remote_notification(
        &upgraded,
        &token,
        "acct-v16",
        PublicationRuntimeMode::Production,
        &mut provider,
        &ReconcileOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        notif_err,
        ReconcileError::Publish(DurablePublishError::Publish(
            PublishError::DraftProtectionModeRejectedOutsideSimulator
        ))
    ));
}

// =============================================================================
// 2. Two independent libraries bidirectional round-trip, divergent offline
//    edits, conflicts, Keep choices, disconnected deletions, vocab counts,
//    duplicate delivery, restart, and idle zero-publish
// =============================================================================

#[test]
fn two_libraries_bidirectional_roundtrip_conflicts_keep_vocab_restart_and_idle_noop() {
    let dest = test_dest("acct-shared", "lib-two-way");
    let mut provider = SimulatedProvider::new();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);
    assert_ne!(
        load_local_state(&db_a).unwrap().writer_id,
        load_local_state(&db_b).unwrap().writer_id
    );

    // Library A imports an EPUB (with cover), a PDF, and a second EPUB (for delete-vs-edit Keep test).
    let epub1_src = dir_a.path().join("dune.epub");
    let pdf1_src = dir_a.path().join("paper.pdf");
    let epub2_src = dir_a.path().join("keepme.epub");
    let epub3_src = dir_a.path().join("deleteme.epub");
    write_fixture_epub(&epub1_src, "Dune", "Frank Herbert", "arrakis-v1", Some((20, 80, 140)));
    write_fixture_pdf(&pdf1_src, "CRDT Paper");
    write_fixture_epub(&epub2_src, "Survive Delete", "Author Two", "keep-body", Some((180, 40, 40)));
    write_fixture_epub(&epub3_src, "Doomed Book", "Author Three", "doomed-body", None);

    let b_epub = books::do_import_epub(epub1_src.to_str().unwrap(), &db_a).unwrap();
    let b_pdf = books::do_import_pdf(pdf1_src.to_str().unwrap(), &db_a).unwrap();
    let b_keep = books::do_import_epub(epub2_src.to_str().unwrap(), &db_a).unwrap();
    let b_del = books::do_import_epub(epub3_src.to_str().unwrap(), &db_a).unwrap();

    // Populate all 9 domains on A.
    books::do_update_reading_progress(&b_epub.id, 35, Some("epubcfi(/6/4!/2/2)"), &db_a).unwrap();
    books::do_update_reading_progress(&b_pdf.id, 40, Some("pdf:v1:p1;r0,0,10,10"), &db_a).unwrap();
    let hl = bookmarks::do_add_highlight(
        &b_epub.id,
        "epubcfi(/6/4!/2/8)",
        Some("yellow"),
        Some("Initial note"),
        Some("Spice"),
        &db_a,
    )
    .unwrap();
    let _bm = bookmarks::do_add_bookmark(&b_pdf.id, "pdf:v1:p1;r1,1,4,4", Some("Intro"), &db_a)
        .unwrap();
    let vw = vocab::do_add_vocab_word(
        &b_epub.id,
        "melange",
        "spice",
        Some("The spice must flow"),
        Some("Dune lore"),
        Some("epubcfi(/6/4)"),
        &db_a,
    )
    .unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_010_000_000), &db_a).unwrap();
    let col = collections::do_create_collection("Favorites", &db_a).unwrap();
    collections::do_add_book_to_collection(&col.id, &b_epub.id, &db_a).unwrap();
    let chat = chats::do_create_chat(&b_epub.id, Some("Dune Chat"), Some("gpt"), &db_a).unwrap();
    chats::do_save_chat_message(&chat.id, "user", "What is spice?", None, None, &db_a).unwrap();
    chats::do_save_chat_message(&chat.id, "assistant", "Melange.", None, None, &db_a).unwrap();

    // Sync A -> provider, then B <- provider.
    let opts = ReconcileOptions::default();
    let rep_a1 = sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    assert!(rep_a1.verified_complete);

    let rep_b1 = sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Launch, &opts);
    assert!(rep_b1.verified_complete);
    assert_eq!(rep_b1.downloads.installed_books, 4);
    assert!(rep_b1.downloads.installed_covers >= 2);
    assert!(rep_b1.affected.book_file_ids.contains(&b_epub.id));
    assert!(rep_b1.affected.cover_book_ids.contains(&b_epub.id));
    // Remote receive MUST NOT trigger a publication loop on B!
    assert!(matches!(rep_b1.publish, PublishCycleOutcome::UpToDate { .. }));
    assert!(list_dirty_revisions(&db_b).unwrap().is_empty());

    // Set a device-local page count on B to verify remote updates preserve local-only columns.
    {
        let conn = db_b.conn.lock().unwrap();
        conn.execute(
            "UPDATE books SET pages = 777 WHERE id = ?1",
            params![b_epub.id],
        )
        .unwrap();
    }

    verify_visible_libraries_match(&db_a, &db_b);

    // ---- Divergent offline edits on BOTH A and B (disconnect A temporarily too) ----
    disconnect_destination(&db_a, &token_a).unwrap();

    // 1. Disconnected deletions on A: delete `b_del` (clean delete) AND `b_keep` (will race B's highlight!).
    books::do_delete_book(&b_del.id, &db_a).unwrap();
    books::do_delete_book(&b_keep.id, &db_a).unwrap();

    // 2. Reading state conflict: A marks `b_epub` Finished (100% preserving locator),
    //    while B turns to page 62%.
    books::do_mark_finished(&b_epub.id, &db_a).unwrap();
    books::do_update_reading_progress(&b_epub.id, 62, Some("epubcfi(/6/10!/4/2)"), &db_b).unwrap();

    // 3. Highlight note conflict + independent color edit:
    //    A edits note to "A note" and color to "green"; B edits note to "B note".
    bookmarks::do_update_highlight_color(&hl.id, "green", &db_a).unwrap();
    bookmarks::do_update_highlight_note(&hl.id, "A note", &db_a).unwrap();
    bookmarks::do_update_highlight_note(&hl.id, "B note", &db_b).unwrap();

    // 4. Simultaneous offline vocab reviews on A and B (+1 each -> total must become 3!).
    vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_020_000_000), &db_a).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "mastered", Some(1_700_030_000_000), &db_b).unwrap();

    // 5. B adds a highlight on `b_keep` (racing A's disconnected delete!) AND imports a new book in reverse direction.
    let surviving_hl = bookmarks::do_add_highlight(
        &b_keep.id,
        "epubcfi(/6/2!/2)",
        Some("pink"),
        Some("Saves book"),
        Some("Passage"),
        &db_b,
    )
    .unwrap();
    let b_from_b_src = dir_b.path().join("from_b.epub");
    write_fixture_epub(&b_from_b_src, "From B", "Author B", "b-direction", Some((10, 190, 90)));
    let b_from_b = books::do_import_epub(b_from_b_src.to_str().unwrap(), &db_b).unwrap();
    chats::do_save_chat_message(&chat.id, "user", "Reply from B", None, None, &db_b).unwrap();

    // Reconnect A and exchange in both directions (with duplicate & reversed listings enabled!).
    let token_a2 = bind_destination(
        &db_a,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    provider.set_list_order_reversed(true);
    provider.set_list_duplicate_entries(true);

    let rep_a2 = sync_and_confirm(&db_a, &token_a2, &mut provider, ReconcileTrigger::Resume, &opts);
    assert!(rep_a2.verified_complete);
    let rep_b2 = sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Periodic, &opts);
    assert!(rep_b2.verified_complete);
    let rep_a3 = sync_and_confirm(&db_a, &token_a2, &mut provider, ReconcileTrigger::Manual, &opts);
    assert!(rep_a3.verified_complete);

    provider.set_list_order_reversed(false);
    provider.set_list_duplicate_entries(false);

    verify_visible_libraries_match(&db_a, &db_b);

    // Check every conflict, deletion, survival, vocab count, and local-only column!
    let proj_b = load_replica_state(&db_b).unwrap().project();
    assert!(!proj_b.books.contains_key(&b_del.id), "disconnected deletion must stay deleted");
    assert!(books::query_book(&db_b, &b_del.id).is_err());
    assert!(proj_b.books.contains_key(&b_from_b.id), "reverse-direction book reached A");
    assert!(books::query_book(&db_a, &b_from_b.id).is_ok());

    // Local-only `pages` preserved on B!
    assert_eq!(books::query_book(&db_b, &b_epub.id).unwrap().pages, Some(777));

    // Finished at 100% wins projection while alternate 62% is retained!
    let rs_proj = &proj_b.reading_states[&b_epub.id];
    assert!(rs_proj.has_conflict);
    assert_eq!(rs_proj.projected.as_ref().unwrap().status, ReadingStatus::Finished);
    assert_eq!(rs_proj.projected.as_ref().unwrap().progress, 100);
    assert_eq!(rs_proj.alternates.len(), 1);
    assert_eq!(rs_proj.alternates[0].position.progress, 62);

    // Competing notes preserved + green color survived!
    let hl_proj = &proj_b.highlights[&hl.id];
    assert_eq!(hl_proj.color.as_deref(), Some("green"));
    assert!(hl_proj.has_note_conflict);
    let note_vals: BTreeSet<Option<String>> = hl_proj
        .note_variants
        .iter()
        .map(|v| v.value.clone())
        .collect();
    assert!(note_vals.contains(&Some("A note".to_string())));
    assert!(note_vals.contains(&Some("B note".to_string())));

    // Vocab review count is exact 1 (initial) + 1 (A) + 1 (B) = 3!
    assert_eq!(vocab::query_vocab_words(&db_a, &b_epub.id).unwrap()[0].review_count, 3);
    assert_eq!(vocab::query_vocab_words(&db_b, &b_epub.id).unwrap()[0].review_count, 3);

    // `b_keep` survived A's deletion because of B's highlight!
    let keep_survival = proj_b.books[&b_keep.id]
        .survived_deletion
        .as_ref()
        .expect("b_keep must show survived_deletion cause");
    assert!(!keep_survival.deletion_authors.is_empty());

    // ---- Exercise explicit Keep choice + conflict resolutions in SQLite! ----
    // 1. User chooses Keep on `b_keep` on B, then removes `surviving_hl` -> `b_keep` MUST stay alive!
    keep_book(&db_b, &b_keep.id, &keep_survival.deletion_authors).unwrap();
    bookmarks::do_remove_highlight(&surviving_hl.id, &db_b).unwrap();

    // 2. Resolve competing highlight notes on B.
    let shown_note_authors: Vec<_> = hl_proj
        .note_variants
        .iter()
        .flat_map(|v| v.authors.iter().copied())
        .collect();
    resolve_highlight_note(
        &db_b,
        &hl.id,
        Some("Merged note A + B".to_string()),
        &shown_note_authors,
    )
    .unwrap();

    // 3. Resolve divergent reading position on B.
    let mut shown_pos_authors = rs_proj.projected_authors.clone();
    for alt in &rs_proj.alternates {
        shown_pos_authors.extend(alt.authors.iter().copied());
    }
    resolve_reading_position(
        &db_b,
        &b_epub.id,
        ReadingPosition::new(ReadingStatus::Reading, 62, Some("epubcfi(/6/10!/4/2)".into()))
            .unwrap(),
        &shown_pos_authors,
    )
    .unwrap();

    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_a, &token_a2, &mut provider, ReconcileTrigger::Manual, &opts);
    verify_visible_libraries_match(&db_a, &db_b);

    let final_proj_a = load_replica_state(&db_a).unwrap().project();
    assert!(final_proj_a.books.contains_key(&b_keep.id), "Keep must preserve book even after removing surviving highlight");
    assert!(final_proj_a.books[&b_keep.id].survived_deletion.is_none());
    assert!(!final_proj_a.highlights[&hl.id].has_note_conflict);
    assert_eq!(final_proj_a.highlights[&hl.id].note.as_deref(), Some("Merged note A + B"));
    assert!(!final_proj_a.reading_states[&b_epub.id].has_conflict);
    assert_eq!(books::query_book(&db_a, &b_epub.id).unwrap().progress, 62);

    // ---- Restart both libraries and verify repeated idle sync publishes NOTHING! ----
    checkpoint_and_drop(db_a);
    checkpoint_and_drop(db_b);
    let db_a = Db::init(dir_a.path()).unwrap();
    let db_b = Db::init(dir_b.path()).unwrap();
    let token_a_re = bind_destination(
        &db_a,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let token_b_re = bind_destination(
        &db_b,
        dest,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();

    provider.clear_ops();
    provider.reset_metrics();
    for trigger in [
        ReconcileTrigger::Launch,
        ReconcileTrigger::Resume,
        ReconcileTrigger::Periodic,
        ReconcileTrigger::Manual,
    ] {
        let idle_a = reconcile(
            &db_a,
            &token_a_re,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            trigger,
            &opts,
        )
        .unwrap();
        assert!(idle_a.verified_complete);
        assert!(idle_a.affected.is_empty());
        assert!(matches!(idle_a.publish, PublishCycleOutcome::UpToDate { .. }));

        let idle_b = reconcile(
            &db_b,
            &token_b_re,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            trigger,
            &opts,
        )
        .unwrap();
        assert!(idle_b.verified_complete);
        assert!(idle_b.affected.is_empty());
        assert!(matches!(idle_b.publish, PublishCycleOutcome::UpToDate { .. }));
    }
    let m = provider.metrics();
    assert_eq!(m.put_requests, 0, "idle sync must publish nothing");
    assert_eq!(m.put_bytes, 0);
    assert_eq!(m.get_requests, 0, "idle sync must download zero objects");
    assert_eq!(m.get_bytes, 0);
    assert_eq!(m.delete_requests, 0);
}

// =============================================================================
// 3. Concurrent desktop & standalone MCP edits racing a receive + `.mcp-notify`
// =============================================================================

#[test]
fn standalone_mcp_edits_racing_receive_and_missed_mcp_notify_recover_cleanly() {
    let dest = test_dest("acct-mcp", "lib-mcp");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);

    let src = dir_a.path().join("shared.epub");
    write_fixture_epub(&src, "MCP Book", "Author", "mcp-body", Some((50, 120, 200)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
    let vw = vocab::do_add_vocab_word(
        &book.id,
        "concurrency",
        "simultaneous execution",
        None,
        None,
        None,
        &db_a,
    )
    .unwrap();

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Launch, &opts);

    // --- Part A: Standalone MCP edits while desktop B is CLOSED (missed `.mcp-notify`) ---
    checkpoint_and_drop(db_b);
    {
        let mcp_db = Db::open_readwrite(&dir_b.path().join("quill.db")).unwrap();
        bookmarks::do_add_highlight(
            &book.id,
            "epubcfi(/6/4!/2)",
            Some("blue"),
            Some("Added by standalone MCP while closed"),
            Some("Excerpt"),
            &mcp_db,
        )
        .unwrap();
        vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_100_000_000), &mcp_db)
            .unwrap();
        // Simulate `.mcp-notify` sentinel written (and overwritten) while desktop was closed.
        fs::write(
            dir_b.path().join(".mcp-notify"),
            r#"{"domain":"books","ts":1700100000000}"#,
        )
        .unwrap();
    }

    // Reopen desktop B and run Launch reconciliation (missed notification recovers!).
    let db_b = Db::init(dir_b.path()).unwrap();
    let token_b = bind_destination(
        &db_b,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let rep_launch_first = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Launch,
        &opts,
    )
    .unwrap();
    assert!(
        rep_launch_first.mcp_notify_recovered,
        "missed .mcp-notify must be detected on first Launch pass"
    );
    provider.confirm_all_staged().unwrap();
    let rep_launch = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Launch,
        &opts,
    )
    .unwrap();
    assert!(rep_launch.verified_complete);

    // A receives B's standalone MCP edits!
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::RemoteNotification, &opts);
    assert_eq!(bookmarks::query_highlights(&db_a, &book.id).unwrap().len(), 1);
    assert_eq!(vocab::query_vocab_words(&db_a, &book.id).unwrap()[0].review_count, 1);

    // --- Part B: Standalone MCP edit racing an incoming remote update + mid-download ---
    let src2 = dir_a.path().join("incoming.epub");
    write_fixture_epub(&src2, "Incoming Racing Book", "Author", "race-body", Some((90, 90, 90)));
    let book2 = books::do_import_epub(src2.to_str().unwrap(), &db_a).unwrap();
    books::do_update_book(&book.id, Some("Title from A"), None, None, None, &db_a).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_200_000_000), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Open a separate read-write MCP connection on B and mutate during B's receive/download hook!
    let mcp_path = dir_b.path().join("quill.db");
    let book_id_for_hook = book.id.clone();
    let book2_id_for_hook = book2.id.clone();
    let vw_id_for_hook = vw.id.clone();
    let mut raced = false;
    let mut hook = |boundary: InstallBoundary, target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::AfterVerifyBeforeInstall
            && target == Some((book2_id_for_hook.as_str(), AssetKind::BookFile))
            && !raced
        {
            raced = true;
            let mcp_db = Db::open_readwrite(&mcp_path).unwrap();
            // Standalone MCP edits book2's title + adds a highlight on book1 + reviews vocab!
            books::do_update_book(
                &book2_id_for_hook,
                Some("Title edited mid-download by MCP"),
                None,
                None,
                None,
                &mcp_db,
            )
            .unwrap();
            bookmarks::do_add_highlight(
                &book_id_for_hook,
                "epubcfi(/6/6!/2)",
                Some("yellow"),
                Some("Racing MCP note"),
                None,
                &mcp_db,
            )
            .unwrap();
            vocab::do_update_vocab_mastery(
                &vw_id_for_hook,
                "mastered",
                Some(1_700_300_000_000),
                &mcp_db,
            )
            .unwrap();
        }
        Ok(())
    };

    let rep_race = reconcile_with_hooks(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::McpNotify,
        &opts,
        Some(&mut hook),
    )
    .unwrap();
    assert!(raced);
    assert_eq!(rep_race.downloads.installed_books, 1);
    provider.confirm_all_staged().unwrap();
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    verify_visible_libraries_match(&db_a, &db_b);
    assert_eq!(
        books::query_book(&db_a, &book2.id).unwrap().title,
        "Title edited mid-download by MCP"
    );
    assert_eq!(books::query_book(&db_a, &book.id).unwrap().title, "Title from A");
    assert_eq!(bookmarks::query_highlights(&db_a, &book.id).unwrap().len(), 2);
    // Reviews: 1 (B closed MCP) + 1 (A) + 1 (B racing MCP) = 3 exact!
    assert_eq!(vocab::query_vocab_words(&db_a, &book.id).unwrap()[0].review_count, 3);
}

// =============================================================================
// 4. Stale account callbacks, cross-library rejection, and mid-download unbind
// =============================================================================

#[test]
fn stale_account_callbacks_cross_library_guard_and_mid_download_account_switch() {
    let dest = test_dest("acct-1", "lib-iso");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);

    let src = dir_a.path().join("iso.epub");
    write_fixture_epub(&src, "Isolated", "Author", "iso-body", Some((10, 20, 30)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Wrong account callback rejected fail-closed with zero local mutations.
    let wrong_acct = deliver_remote_notification(
        &db_b,
        &token_b,
        "acct-other",
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(wrong_acct, ReconcileError::StaleCallback { .. }));
    assert!(books::query_books(&db_b, None, None, None, None, 100).unwrap().books.is_empty());

    // Disconnect invalidates old token for callbacks and reconcile.
    disconnect_destination(&db_b, &token_b).unwrap();
    let stale_after_disc = deliver_remote_notification(
        &db_b,
        &token_b,
        "acct-1",
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(stale_after_disc, ReconcileError::StaleCallback { .. }));

    // Reconnect (disconnect bumped 1->2, reconnect bumps 2->3), then simulate
    // account switch MID-DOWNLOAD at AfterVerifyBeforeInstall!
    let token_b2 = bind_destination(
        &db_b,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert_eq!(token_b2.binding_epoch, 3);

    let db_b_clone = db_b.clone();
    let mut switched = false;
    let mut switch_hook = |boundary: InstallBoundary, target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::AfterVerifyBeforeInstall
            && target == Some((book.id.as_str(), AssetKind::BookFile))
            && !switched
        {
            switched = true;
            handle_account_change(&db_b_clone, "simulator", Some("acct-2")).unwrap();
        }
        Ok(())
    };
    let mid_err = reconcile_with_hooks(
        &db_b,
        &token_b2,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
        Some(&mut switch_hook),
    )
    .unwrap_err();
    assert!(switched);
    assert!(matches!(
        mid_err,
        ReconcileError::Publish(DurablePublishError::StaleBinding { .. })
    ));
    // Book file must NOT have been installed under switched account!
    let b_row = books::query_book(&db_b, &book.id).unwrap();
    assert!(!db_b.resolve_path(&b_row.file_path).exists());
    // Stale notification from old token must remain rejected while paused!
    assert!(matches!(
        deliver_remote_notification(
            &db_b,
            &token_b2,
            "acct-1",
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            &opts,
        ),
        Err(ReconcileError::StaleCallback { .. })
    ));

    // Resume once acct-1 returns; book installs cleanly.
    let token_b3 = resume_destination_if_account_matches(
        &db_b,
        &dest,
        "acct-1",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let rep = deliver_remote_notification(
        &db_b,
        &token_b3,
        "acct-1",
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        &opts,
    )
    .unwrap();
    assert!(rep.verified_complete);
    assert!(db_b.resolve_path(&b_row.file_path).exists());

    // Cross-library entry injected into list_prefix fails closed with CrossLibraryObject!
    let other_lib = LibraryId::parse("other-lib").unwrap();
    let bogus_key = ObjectKey::manifest(other_lib, WriterId::from_uuid(Uuid::new_v4()), 1).unwrap();
    let writers_prefix = format!("v2/libraries/{}/writers/", dest.library_id.as_str());
    provider.inject_extra_list_entry(
        writers_prefix.clone(),
        ObjectSummary {
            key: bogus_key,
            meta: ObjectMeta::from_bytes(b"{}"),
        },
    );
    let cross_err = reconcile(
        &db_b,
        &token_b3,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(
        cross_err,
        ReconcileError::Publish(DurablePublishError::Format(
            FormatError::CrossLibraryObject { .. }
        )) | ReconcileError::Format(FormatError::CrossLibraryObject { .. })
    ));
    provider.clear_extra_list_entries(&writers_prefix);
}

// =============================================================================
// 5. Safe local-writer pruning, fresh 3rd library join after pruning, and
//    skipping unsafe cleanup under uncertainty
// =============================================================================

#[test]
fn safe_pruning_retains_latest_three_plus_staged_preserves_other_writers_and_third_library_joins() {
    let dest = test_dest("acct-prune", "lib-prune");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);
    let writer_a = load_local_state(&db_a).unwrap().writer_id;
    let writer_b = load_local_state(&db_b).unwrap().writer_id;

    // A imports 2 books (one will be deleted in Gen 2 -> deletion marker must survive pruning!).
    let src1 = dir_a.path().join("p1.epub");
    let src2 = dir_a.path().join("p2.epub");
    write_fixture_epub(&src1, "Prune Survivor", "Author", "survive-body", Some((70, 70, 210)));
    write_fixture_epub(&src2, "Prune Deleted", "Author", "deleted-body", None);
    let b1 = books::do_import_epub(src1.to_str().unwrap(), &db_a).unwrap();
    let b2 = books::do_import_epub(src2.to_str().unwrap(), &db_a).unwrap();

    // Gen 1 on A.
    let r1 = sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    assert!(matches!(r1.prune, PruneOutcome::NotNeeded));

    // Library B syncs and publishes its own book (B Gen 1) so we prove B is untouched by A's pruning!
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Launch, &opts);
    let src_b = dir_b.path().join("pb.epub");
    write_fixture_epub(&src_b, "Book From B", "Author B", "b-body", Some((210, 70, 70)));
    let b_b = books::do_import_epub(src_b.to_str().unwrap(), &db_b).unwrap();
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    // Gen 2 on A: delete b2 + receive b_b.
    books::do_delete_book(&b2.id, &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Gen 3 on A: page turn (changes reading_state chunk!).
    books::do_update_reading_progress(&b1.id, 20, Some("epubcfi(/6/4)"), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    let blobs_before_prune: BTreeSet<ObjectKey> = provider
        .confirmed_keys()
        .into_iter()
        .filter(|k| matches!(k, ObjectKey::Blob { .. }))
        .collect();
    let b_objects_before_prune: BTreeSet<ObjectKey> = provider
        .confirmed_keys()
        .into_iter()
        .filter(|k| {
            matches!(
                k,
                ObjectKey::Manifest { writer_id, .. } | ObjectKey::Chunk { writer_id, .. }
                    if *writer_id == writer_b
            )
        })
        .collect();
    assert!(!blobs_before_prune.is_empty());
    assert!(!b_objects_before_prune.is_empty());

    // Gen 4 on A: another page turn -> triggers pruning of Gen 1 manifest + Gen 1 reading_state chunk!
    books::do_update_reading_progress(&b1.id, 40, Some("epubcfi(/6/6)"), &db_a).unwrap();
    let r4 = sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    match r4.prune {
        PruneOutcome::Pruned {
            writer_id,
            retained_generations,
            deleted_manifests,
            deleted_chunks,
        } => {
            assert_eq!(writer_id, writer_a);
            assert_eq!(retained_generations, vec![4, 3, 2]);
            assert_eq!(deleted_manifests.len(), 1);
            assert!(deleted_manifests[0].as_str().ends_with("00000000000000000001.json"));
            assert!(!deleted_chunks.is_empty(), "unreachable Gen 1 chunks must be pruned");
        }
        other => panic!("expected Pruned after Gen 4, got {other:?}"),
    }

    // Gen 5 on A: add a highlight + turn page, AND test uncertainty skip when a retained manifest is hidden!
    books::do_update_reading_progress(&b1.id, 60, Some("epubcfi(/6/8)"), &db_a).unwrap();
    bookmarks::do_add_highlight(&b1.id, "epubcfi(/6/8!/2)", Some("green"), Some("Keep"), None, &db_a)
        .unwrap();
    // Stage & confirm Gen 5 manually, then hide retained Gen 4 manifest to test uncertainty skip!
    publish_cycle(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    publish_cycle(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    let gen4_key = ObjectKey::manifest(dest.library_id.clone(), writer_a, 4).unwrap();
    provider.hide_key(gen4_key.clone());
    let skipped = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(matches!(skipped, PruneOutcome::SkippedUnsafe { .. }));
    // Gen 2 must STILL exist because pruning skipped safely under uncertainty!
    let gen2_key = ObjectKey::manifest(dest.library_id.clone(), writer_a, 2).unwrap();
    assert!(provider.head(&gen2_key).unwrap().is_some());

    // Reveal Gen 4 and stage an active Gen 6 locally to prove staged work is ALSO retained during pruning!
    provider.reveal_key(&gen4_key);
    books::do_update_reading_progress(&b1.id, 80, Some("epubcfi(/6/10)"), &db_a).unwrap();
    stage_or_resume_local(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap();
    assert!(load_staged_generation_summary(&db_a, &dest).unwrap().is_some());

    let pruned_with_stage = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(matches!(
        pruned_with_stage,
        PruneOutcome::Pruned {
            retained_generations,
            ..
        } if retained_generations == vec![5, 4, 3]
    ));
    assert!(provider.head(&gen2_key).unwrap().is_none(), "Gen 2 pruned after Gen 5");

    // Verify ALL shared blobs and ALL Writer B objects remained 100% untouched!
    let blobs_after_prune: BTreeSet<ObjectKey> = provider
        .confirmed_keys()
        .into_iter()
        .filter(|k| matches!(k, ObjectKey::Blob { .. }))
        .collect();
    let b_objects_after_prune: BTreeSet<ObjectKey> = provider
        .confirmed_keys()
        .into_iter()
        .filter(|k| {
            matches!(
                k,
                ObjectKey::Manifest { writer_id, .. } | ObjectKey::Chunk { writer_id, .. }
                    if *writer_id == writer_b
            )
        })
        .collect();
    assert_eq!(blobs_after_prune, blobs_before_prune, "shared blobs must never be pruned");
    assert_eq!(b_objects_after_prune, b_objects_before_prune, "other writers must never be pruned");

    // Finish confirming staged Gen 6 so A and B converge, then join a FRESH 3RD LIBRARY C after pruning!
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    let (_dir_c, db_c, token_c) = init_bound_replica(&dest);
    let rep_c = sync_and_confirm(&db_c, &token_c, &mut provider, ReconcileTrigger::Launch, &opts);
    assert!(rep_c.verified_complete);
    assert_eq!(rep_c.downloads.installed_books, 2);
    verify_visible_libraries_match(&db_a, &db_c);
    verify_visible_libraries_match(&db_b, &db_c);
    // Deletion marker for b2 MUST still be preserved in C!
    assert!(books::query_book(&db_c, &b2.id).is_err());
    assert!(load_replica_state(&db_c).unwrap().books.contains_key(&b2.id));
    assert!(books::query_book(&db_c, &b_b.id).is_ok());
}

// =============================================================================
// 6. Partial visibility (incomplete generation), corrupt objects, and
//    incompatible future format / unsupported protection mode
// =============================================================================

#[test]
fn incomplete_generation_preserves_prior_state_continues_other_writers_and_incompatible_pauses() {
    let dest = test_dest("acct-fault", "lib-fault");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);
    let (_dir_c, db_c, token_c) = init_bound_replica(&dest);
    let writer_a = load_local_state(&db_a).unwrap().writer_id;

    // A publishes Gen 1 -> C receives A Gen 1 cleanly.
    let src_a = dir_a.path().join("a1.epub");
    write_fixture_epub(&src_a, "A Gen 1", "Author A", "a-g1", Some((10, 10, 200)));
    let ba = books::do_import_epub(src_a.to_str().unwrap(), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    let rc1 = sync_and_confirm(&db_c, &token_c, &mut provider, ReconcileTrigger::Launch, &opts);
    assert!(rc1.verified_complete);
    let verified_ts_1 = rc1.last_verified_sync_at.unwrap();

    // Now A publishes Gen 2 (page turn to 75%), AND we hide A Gen 2's reading_state chunk!
    books::do_update_reading_progress(&ba.id, 75, Some("epubcfi(/6/12)"), &db_a).unwrap();
    provider.clear_ops();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let gen2_rs_chunk = provider
        .newly_staged_keys()
        .into_iter()
        .find(|k| matches!(k, ObjectKey::Chunk { kind: ChunkKind::ReadingState, .. }))
        .expect("Gen 2 reading_state chunk");
    provider.hide_key(gen2_rs_chunk.clone());

    // Meanwhile Writer B publishes its own book!
    let src_b = dir_b.path().join("b1.epub");
    write_fixture_epub(&src_b, "B Independent", "Author B", "b-g1", Some((200, 10, 10)));
    let bb = books::do_import_epub(src_b.to_str().unwrap(), &db_b).unwrap();
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    // C reconciles: MUST preserve A Gen 1 (progress 0), record pending_incomplete=2 for A,
    // NOT advance last_verified_sync_at, AND STILL apply Writer B's book cleanly!
    let opts_t2 = ReconcileOptions {
        now_ms: Some(verified_ts_1 + 10_000),
        ..Default::default()
    };
    let rc2 = reconcile(
        &db_c,
        &token_c,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts_t2,
    )
    .unwrap();
    assert!(!rc2.verified_complete, "incomplete writer must prevent premature verified_complete");
    assert_eq!(rc2.last_verified_sync_at, Some(verified_ts_1), "must not advance last_verified_sync_at");
    assert_eq!(books::query_book(&db_c, &ba.id).unwrap().progress, 0, "A Gen 1 preserved");
    assert_eq!(books::query_book(&db_c, &bb.id).unwrap().title, "B Independent", "Writer B continued safely");
    assert!(db_c.resolve_path(&books::query_book(&db_c, &bb.id).unwrap().file_path).exists());
    let recv_states = load_writer_receive_states(&db_c, &dest).unwrap();
    let a_state = recv_states.iter().find(|s| s.writer_id == writer_a).unwrap();
    assert_eq!(a_state.last_applied_generation, 1);
    assert_eq!(a_state.pending_incomplete_generation, Some(2));

    // Reveal A Gen 2's chunk -> C applies Gen 2 cleanly and advances last_verified_sync_at!
    provider.reveal_key(&gen2_rs_chunk);
    let opts_t3 = ReconcileOptions {
        now_ms: Some(verified_ts_1 + 20_000),
        ..Default::default()
    };
    let rc3 = reconcile(
        &db_c,
        &token_c,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts_t3,
    )
    .unwrap();
    assert!(rc3.verified_complete);
    assert_eq!(rc3.last_verified_sync_at, Some(verified_ts_1 + 20_000));
    assert_eq!(books::query_book(&db_c, &ba.id).unwrap().progress, 75);

    // Inject a future format_version=3 manifest on another writer -> MUST pause C without downgrade!
    let future_writer = WriterId::from_uuid(Uuid::new_v4());
    let future_key = ObjectKey::manifest(dest.library_id.clone(), future_writer, 1).unwrap();
    let future_manifest = format!(
        r#"{{"blobs":[],"chunks":{{}},"format_version":3,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        dest.library_id.as_str(),
        future_writer
    );
    provider
        .inject_remote_object(future_key, future_manifest.into_bytes())
        .unwrap();

    let err = reconcile(
        &db_c,
        &token_c,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ReconcileError::RemoteFormatUnsupported { .. }
            | ReconcileError::Publish(DurablePublishError::RemoteFormatUnsupported { .. })
    ));
    let dest_rec = load_destination(&db_c, &dest).unwrap().unwrap();
    assert_eq!(dest_rec.status, DestinationStatus::PausedUnsupported);
    assert!(!dest_rec.is_active);
    // Existing verified local data stays 100% intact!
    assert_eq!(books::query_book(&db_c, &ba.id).unwrap().progress, 75);
}

// =============================================================================
// 7. Interrupt every install boundary, unavailable book, corrupt blob,
//    missing cover & damaged file/row repair, durable cancel/retry, mid-download
//    delete, failed confirmation, and restored writer
// =============================================================================

#[test]
fn interrupt_every_install_boundary_reopen_and_retry_without_damage() {
    let dest = test_dest("acct-bound", "lib-bound");
    let opts = ReconcileOptions::default();

    for boundary in [
        InstallBoundary::AfterMetadataMergeBeforeDownloads,
        InstallBoundary::AfterClaimBeforeFetch,
        InstallBoundary::AfterFetchBeforeVerify,
        InstallBoundary::AfterVerifyBeforeInstall,
        InstallBoundary::AfterFileRenameBeforeDbCommit,
    ] {
        let mut provider = SimulatedProvider::new();
        let (dir_a, db_a, token_a) = init_bound_replica(&dest);
        let (dir_b, db_b, token_b) = init_bound_replica(&dest);

        let src = dir_a.path().join("crash_install.epub");
        write_fixture_epub(
            &src,
            &format!("Boundary {boundary:?}"),
            "Author",
            "install-boundary-body",
            Some((120, 40, 180)),
        );
        let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
        let orig_bytes = fs::read(db_a.resolve_path(&book.file_path)).unwrap();
        sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

        let target_book = book.id.clone();
        let mut fired = false;
        let mut crash_hook = |b: InstallBoundary, target: Option<(&str, AssetKind)>| {
            let matches_target = match b {
                InstallBoundary::AfterMetadataMergeBeforeDownloads => true,
                InstallBoundary::AfterFileRenameBeforeDbCommit => {
                    target == Some((target_book.as_str(), AssetKind::BookFile))
                }
                _ => target == Some((target_book.as_str(), AssetKind::BookFile)),
            };
            if b == boundary && matches_target && !fired {
                fired = true;
                return Err(format!("simulated crash at {b:?}"));
            }
            Ok(())
        };

        let err = reconcile_with_hooks(
            &db_b,
            &token_b,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            ReconcileTrigger::Launch,
            &opts,
            Some(&mut crash_hook),
        )
        .unwrap_err();
        assert!(fired, "boundary {boundary:?} must have triggered");
        assert!(matches!(err, ReconcileError::InterruptedAtBoundary { .. }));
        // Verified timestamp MUST NOT have advanced prematurely!
        assert!(load_reconcile_state(&db_b, &dest)
            .unwrap()
            .and_then(|s| s.last_verified_sync_at)
            .is_none());

        // Close & reopen DB B, then resume cleanly!
        checkpoint_and_drop(db_b);
        let db_b = Db::init(dir_b.path()).unwrap();
        let token_b = bind_destination(
            &db_b,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        if boundary == InstallBoundary::AfterFileRenameBeforeDbCommit {
            // File was already atomically renamed; recovery must NOT re-download it!
            provider.reset_metrics();
        }
        let resumed = reconcile(
            &db_b,
            &token_b,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            ReconcileTrigger::Resume,
            &opts,
        )
        .unwrap();
        assert!(resumed.verified_complete, "resume after {boundary:?} must complete cleanly");
        assert!(load_download_queue(&db_b, &dest).unwrap().is_empty());

        if boundary == InstallBoundary::AfterFileRenameBeforeDbCommit {
            let blob_gets: usize = provider
                .metrics()
                .read_keys
                .iter()
                .filter(|(k, _)| matches!(k, ObjectKey::Blob { .. }))
                .count();
            assert_eq!(blob_gets, 0, "post-rename recovery must not re-download verified file");
        }

        let installed_row = books::query_book(&db_b, &book.id).unwrap();
        let installed_bytes = fs::read(db_b.resolve_path(&installed_row.file_path)).unwrap();
        assert_eq!(installed_bytes, orig_bytes);
        assert_eq!(installed_row.cover_data, book.cover_data);
    }
}

#[test]
fn unavailable_book_corrupt_blob_cancel_repair_mid_download_delete_and_restored_writer() {
    let dest = test_dest("acct-repair", "lib-repair");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);

    // Import 3 books on A (b3 will be deleted before B repairs, proving repair never resurrects deletions!).
    let src1 = dir_a.path().join("r1.epub");
    let src2 = dir_a.path().join("r2.epub");
    let src3 = dir_a.path().join("r3.epub");
    write_fixture_epub(&src1, "Repair One", "Author", "r1-body", Some((25, 175, 25)));
    write_fixture_epub(&src2, "Repair Two", "Author", "r2-body", Some((175, 25, 175)));
    write_fixture_epub(&src3, "Deleted Three", "Author", "r3-body", None);

    let b1 = books::do_import_epub(src1.to_str().unwrap(), &db_a).unwrap();
    let b2 = books::do_import_epub(src2.to_str().unwrap(), &db_a).unwrap();
    let b3 = books::do_import_epub(src3.to_str().unwrap(), &db_a).unwrap();
    let hl1 = bookmarks::do_add_highlight(
        &b1.id,
        "epubcfi(/6/4!/2)",
        Some("yellow"),
        Some("Important note"),
        Some("Text"),
        &db_a,
    )
    .unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Delete b3 on A before B receives.
    books::do_delete_book(&b3.id, &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Hide b1's book blob (unavailable book!) and corrupt b2's cover once (SQLite header payload!).
    let state_a = load_replica_state(&db_a).unwrap();
    let b1_file_digest = Sha256Digest::parse_canonical(&state_a.books[&b1.id].file_ref.digest).unwrap();
    let b1_file_key = ObjectKey::blob(dest.library_id.clone(), b1_file_digest);
    let b2_cover_digest = Sha256Digest::parse_canonical(
        &state_a.books[&b2.id].cover_ref.as_ref().unwrap().digest,
    )
    .unwrap();
    let b2_cover_key = ObjectKey::blob(dest.library_id.clone(), b2_cover_digest);

    provider.hide_key(b1_file_key.clone());
    provider.corrupt_next_get(b2_cover_key.clone(), b"SQLite format 3\0forged-cover".to_vec());

    let t0 = 1_700_500_000_000i64;
    let rep1 = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Launch,
        &ReconcileOptions {
            now_ms: Some(t0),
            ..Default::default()
        },
    )
    .unwrap();
    // b2's book file AND b1's cover MUST still install despite b1 file unavailable & b2 cover corrupt!
    assert_eq!(rep1.downloads.installed_books, 1);
    assert_eq!(rep1.downloads.installed_covers, 1);
    assert_eq!(rep1.downloads.failed, 2);
    assert!(!rep1.verified_complete, "failed downloads must prevent premature success");
    assert!(rep1.last_verified_sync_at.is_none());
    assert!(db_b.resolve_path(&books::query_book(&db_b, &b2.id).unwrap().file_path).exists());

    // Durably cancel b1's download, reopen DB, run periodic pass -> stays cancelled!
    assert!(cancel_download(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &b1.id,
        AssetKind::BookFile,
    )
    .unwrap());
    checkpoint_and_drop(db_b);
    let db_b = Db::init(dir_b.path()).unwrap();
    let token_b = bind_destination(
        &db_b,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    provider.reveal_key(&b1_file_key);
    let rep_cancelled = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &ReconcileOptions {
            now_ms: Some(t0 + 60_000),
            ..Default::default()
        },
    )
    .unwrap();
    // b2's cover retries after backoff and installs; b1's book remains cancelled!
    assert_eq!(rep_cancelled.downloads.installed_covers, 1);
    assert_eq!(rep_cancelled.downloads.skipped_cancelled, 1);
    assert!(!rep_cancelled.verified_complete);
    let q = load_download_queue(&db_b, &dest).unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].status, DownloadStatus::Cancelled);

    // Explicitly retry b1's download -> installs and completes!
    assert!(retry_download(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &b1.id,
        AssetKind::BookFile,
    )
    .unwrap());
    let rep_ok = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            now_ms: Some(t0 + 70_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep_ok.verified_complete);
    assert_eq!(rep_ok.last_verified_sync_at, Some(t0 + 70_000));
    verify_visible_libraries_match(&db_a, &db_b);

    // ---- Post-receipt local damage & repair (missing cover, damaged file, damaged row!) ----
    let orig_b1_bytes = fs::read(db_b.resolve_path(&books::query_book(&db_b, &b1.id).unwrap().file_path)).unwrap();
    let orig_b2_path = db_b.resolve_path(&books::query_book(&db_b, &b2.id).unwrap().file_path);
    let orig_b2_bytes = fs::read(&orig_b2_path).unwrap();

    // Damage: (1) wipe b1's cover_data in SQLite, (2) corrupt b2's book file on disk,
    // (3) delete visible highlight row hl1 out-of-band!
    {
        let conn = db_b.conn.lock().unwrap();
        conn.execute("UPDATE books SET cover_data = NULL WHERE id = ?1", params![b1.id])
            .unwrap();
        conn.execute("DELETE FROM highlights WHERE id = ?1", params![hl1.id])
            .unwrap();
    }
    fs::write(&orig_b2_path, b"corrupted-book-bytes").unwrap();

    // First test that a failed/corrupt repair attempt keeps existing file intact on failure!
    let b2_file_digest = Sha256Digest::parse_canonical(&state_a.books[&b2.id].file_ref.digest).unwrap();
    let b2_file_key = ObjectKey::blob(dest.library_id.clone(), b2_file_digest);
    provider.corrupt_next_get(b2_file_key, b"wrong-replacement".to_vec());
    let rep_repair_1 = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Repair,
        &ReconcileOptions {
            now_ms: Some(t0 + 80_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep_repair_1.affected.highlight_ids.contains(&hl1.id), "damaged visible row repaired");
    assert!(rep_repair_1.affected.cover_book_ids.contains(&b1.id), "missing cover repaired");
    assert_eq!(fs::read(&orig_b2_path).unwrap(), b"corrupted-book-bytes", "failed replacement must not overwrite file with partial/corrupt bytes");
    assert!(!rep_repair_1.verified_complete);

    // Retry repair -> b2's file atomically restored; deleted b3 NEVER resurrected!
    let rep_repair_2 = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Repair,
        &ReconcileOptions {
            now_ms: Some(t0 + 90_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep_repair_2.verified_complete);
    assert!(rep_repair_2.affected.book_file_ids.contains(&b2.id));
    assert_eq!(fs::read(&orig_b2_path).unwrap(), orig_b2_bytes);
    assert_eq!(
        fs::read(db_b.resolve_path(&books::query_book(&db_b, &b1.id).unwrap().file_path)).unwrap(),
        orig_b1_bytes
    );
    assert!(books::query_book(&db_b, &b3.id).is_err(), "repair must never resurrect deleted b3");

    // ---- Deletion mid-download: book deleted before install must not resurrect or leave stray file ----
    let src4 = dir_a.path().join("mid_del.epub");
    write_fixture_epub(&src4, "Delete Mid Download", "Author", "mid-del-body", Some((5, 5, 5)));
    let b4 = books::do_import_epub(src4.to_str().unwrap(), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    let db_b_for_del = db_b.clone();
    let b4_id = b4.id.clone();
    let mut del_fired = false;
    let mut del_hook = |boundary: InstallBoundary, target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::AfterVerifyBeforeInstall
            && target == Some((b4_id.as_str(), AssetKind::BookFile))
            && !del_fired
        {
            del_fired = true;
            books::do_delete_book(&b4_id, &db_b_for_del).unwrap();
        }
        Ok(())
    };
    let rep_mid_del = reconcile_with_hooks(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
        Some(&mut del_hook),
    )
    .unwrap();
    assert!(del_fired);
    assert_eq!(rep_mid_del.downloads.skipped_stale, 1);
    assert!(books::query_book(&db_b, &b4.id).is_err());
    assert!(!dir_b.path().join(format!("books/{}.epub", b4.id)).exists());
    // Confirm B's deletion publish!
    provider.confirm_all_staged().unwrap();
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    // ---- Failed confirmation + Restored writer recovery ----
    // Snapshot Library A BEFORE A makes Gen N+1, simulating a Time Machine restore!
    let backup_dir = TempDir::new().unwrap();
    checkpoint_and_drop(db_a);
    copy_dir_recursive(dir_a.path(), backup_dir.path(), false); // exclude install token!
    let db_a = Db::init(dir_a.path()).unwrap();
    let token_a = bind_destination(
        &db_a,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();

    // Live A edits b1 and fails confirmation on one object first -> verify no premature success!
    books::do_update_book(&b1.id, Some("Live A Updated Title"), None, None, None, &db_a).unwrap();
    let rep_staged = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert!(!rep_staged.verified_complete, "unconfirmed staged publish must not claim verified_complete");
    let pending_keys = provider.pending_staged_keys();
    assert!(!pending_keys.is_empty());
    provider.fail_staged(&pending_keys[0], "simulated upload failure").unwrap();
    let rep_failed_conf = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(!rep_failed_conf.verified_complete);
    // Retry and confirm Live A cleanly.
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let live_a_writer = load_local_state(&db_a).unwrap().writer_id;

    // Now open the RESTORED backup (missing `.sync-install-token`!) -> automatically rotates writer,
    // preserves an offline edit made on the restored copy, merges Live A's newer generation into
    // BOTH sync_* AND visible SQLite tables, and converges!
    let db_restored = Db::init(backup_dir.path()).unwrap();
    let restored_writer = load_local_state(&db_restored).unwrap().writer_id;
    assert_ne!(restored_writer, live_a_writer, "restored DB must rotate writer UUID");
    books::do_update_book(&b2.id, Some("Restored Offline Edit"), None, None, None, &db_restored)
        .unwrap();
    let token_restored = bind_destination(
        &db_restored,
        dest,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    sync_and_confirm(&db_restored, &token_restored, &mut provider, ReconcileTrigger::Launch, &opts);
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    verify_visible_libraries_match(&db_a, &db_restored);
    assert_eq!(books::query_book(&db_restored, &b1.id).unwrap().title, "Live A Updated Title");
    assert_eq!(books::query_book(&db_a, &b2.id).unwrap().title, "Restored Offline Edit");
}

// =============================================================================
// 8. 359-book benchmark: initial sync, one page turn, one changed note, idle
// =============================================================================

/// Fast synthetic 359-book seeder using real SQLite rows, real files in `books/`,
/// real PNG covers in `books.cover_data`, and real M3a `SyncTxContext` capture.
fn seed_359_synthetic_books(db: &Db) -> (String, String) {
    let books_dir = db.data_dir.join("books");
    fs::create_dir_all(&books_dir).unwrap();

    // Prepare 359 distinct files + covers outside the write transaction.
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
                format!("%PDF-1.4\n% synthetic book {i:03} padding {}\n%%EOF\n", "x".repeat(512))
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
                ctx.record_chat_created(tx, &chat_id, &b.id, "Bench Chat", Some("gpt"), false, None, ts)?;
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

fn count_keys_by_kind(entries: &[(ObjectKey, u64)]) -> (usize, usize, usize, usize, usize, usize) {
    let mut manifests = 0;
    let mut catalog = 0;
    let mut reading_state = 0;
    let mut annotations = 0;
    let mut chats = 0;
    let mut blobs = 0;
    for (k, _) in entries {
        match k {
            ObjectKey::Manifest { .. } => manifests += 1,
            ObjectKey::Blob { .. } | ObjectKey::MigrationBaseline { .. } => blobs += 1,
            ObjectKey::Chunk { kind, .. } => match kind {
                ChunkKind::Catalog => catalog += 1,
                ChunkKind::ReadingState => reading_state += 1,
                ChunkKind::Annotations => annotations += 1,
                ChunkKind::ChatHistory | ChunkKind::OrphanChatMessages => chats += 1,
            },
        }
    }
    (manifests, catalog, reading_state, annotations, chats, blobs)
}

fn bytes_by_kind(entries: &[(ObjectKey, u64)]) -> (u64, u64, u64, u64, u64, u64) {
    let mut manifests = 0u64;
    let mut catalog = 0u64;
    let mut reading_state = 0u64;
    let mut annotations = 0u64;
    let mut chats = 0u64;
    let mut blobs = 0u64;
    for (k, bytes) in entries {
        match k {
            ObjectKey::Manifest { .. } => manifests += bytes,
            ObjectKey::Blob { .. } | ObjectKey::MigrationBaseline { .. } => blobs += bytes,
            ObjectKey::Chunk { kind, .. } => match kind {
                ChunkKind::Catalog => catalog += bytes,
                ChunkKind::ReadingState => reading_state += bytes,
                ChunkKind::Annotations => annotations += bytes,
                ChunkKind::ChatHistory | ChunkKind::OrphanChatMessages => chats += bytes,
            },
        }
    }
    (manifests, catalog, reading_state, annotations, chats, blobs)
}

fn format_byte_breakdown(label: &str, entries: &[(ObjectKey, u64)]) -> String {
    let (m, cat, rs, ann, ch, bl) = bytes_by_kind(entries);
    let chunks_total = cat + rs + ann + ch;
    format!(
        "{label:<28} | total={:<8} (manifest={m} chunks={chunks_total} [catalog={cat} reading_state={rs} annotations={ann} chats={ch}] blobs={bl})",
        m + chunks_total + bl
    )
}

fn format_metrics_line(label: &str, m: &ProviderMetrics) -> String {
    format!(
        "{label:<28} | reqs={:<4} (put={} get={} head={} list={} conf={} del={}) | put_bytes={:<8} get_bytes={:<8}",
        m.total_requests(),
        m.put_requests,
        m.get_requests,
        m.head_requests,
        m.list_requests,
        m.confirmation_status_requests,
        m.delete_requests,
        m.put_bytes,
        m.get_bytes,
    )
}

#[test]
fn benchmark_359_books_initial_page_turn_changed_note_and_idle() {
    let dest = test_dest("acct-bench", "lib-359");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (_dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);
    let (target_book_id, target_hl_id) = seed_359_synthetic_books(&db_a);

    // 1. Initial sync (359 books + 359 covers + 20 chats + highlight + collection).
    provider.reset_metrics();
    let rep_a_init = sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let m_init_pub = provider.metrics();
    assert!(rep_a_init.verified_complete);

    provider.reset_metrics();
    let rep_b_init = sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Launch, &opts);
    let m_init_recv = provider.metrics();
    assert!(rep_b_init.verified_complete);
    assert_eq!(rep_b_init.downloads.installed_books, 359);
    assert_eq!(rep_b_init.downloads.installed_covers, 359);
    assert_eq!(books::query_books(&db_b, None, None, None, None, 400).unwrap().total, 359);

    // 2. One page turn on 1 of 359 books.
    books::do_update_reading_progress(&target_book_id, 55, Some("epubcfi(/6/14!/2)"), &db_a)
        .unwrap();
    provider.reset_metrics();
    let rep_a_page = sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let m_page_pub = provider.metrics();
    assert!(rep_a_page.verified_complete);

    let (pm, pc, prs, pa, pch, pbl) = count_keys_by_kind(&m_page_pub.put_keys);
    assert_eq!((pm, pc, prs, pa, pch, pbl), (1, 0, 1, 0, 0, 0), "page turn publisher must upload ONLY reading_state + manifest");

    provider.reset_metrics();
    let rep_b_page = sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::RemoteNotification, &opts);
    let m_page_recv = provider.metrics();
    assert!(rep_b_page.verified_complete);
    assert!(rep_b_page.receive.used_delta_chunk_fast_path);
    assert_eq!(books::query_book(&db_b, &target_book_id).unwrap().progress, 55);

    let (_rm, rc, rrs, ra, rch, rbl) = count_keys_by_kind(&m_page_recv.read_keys);
    assert_eq!((rc, rrs, ra, rch, rbl), (0, 1, 0, 0, 0), "page turn receiver must read ZERO catalog/annotations/chat/blob bytes");
    assert_eq!(m_page_recv.put_requests, 0);

    // 3. One changed note on 1 highlight.
    bookmarks::do_update_highlight_note(&target_hl_id, "Updated benchmark note", &db_a).unwrap();
    provider.reset_metrics();
    let rep_a_note = sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let m_note_pub = provider.metrics();
    assert!(rep_a_note.verified_complete);

    let (nm, nc, nrs, na, nch, nbl) = count_keys_by_kind(&m_note_pub.put_keys);
    assert_eq!((nm, nc, nrs, na, nch, nbl), (1, 0, 0, 1, 0, 0), "changed note publisher must upload ONLY annotations + manifest");

    provider.reset_metrics();
    let rep_b_note = sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::RemoteNotification, &opts);
    let m_note_recv = provider.metrics();
    assert!(rep_b_note.verified_complete);
    assert!(rep_b_note.receive.used_delta_chunk_fast_path);
    assert_eq!(
        bookmarks::query_highlights(&db_b, &target_book_id).unwrap()[0].note.as_deref(),
        Some("Updated benchmark note")
    );
    let (_rnm, rnc, rnrs, rna, rnch, rnbl) = count_keys_by_kind(&m_note_recv.read_keys);
    assert_eq!((rnc, rnrs, rna, rnch, rnbl), (0, 0, 1, 0, 0), "changed note receiver must read ZERO catalog/reading_state/chat/blob bytes");
    assert_eq!(m_note_recv.put_requests, 0);

    // 4. Idle pass on BOTH A and B.
    provider.reset_metrics();
    let rep_a_idle = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    let m_idle_a = provider.metrics();
    assert!(rep_a_idle.verified_complete);
    assert!(rep_a_idle.affected.is_empty());
    assert_eq!(m_idle_a.put_requests, 0);
    assert_eq!(m_idle_a.put_bytes, 0);
    assert_eq!(m_idle_a.get_requests, 0);
    assert_eq!(m_idle_a.get_bytes, 0);

    provider.reset_metrics();
    let rep_b_idle = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    let m_idle_b = provider.metrics();
    assert!(rep_b_idle.verified_complete);
    assert!(rep_b_idle.affected.is_empty());
    assert_eq!(m_idle_b.put_requests, 0);
    assert_eq!(m_idle_b.put_bytes, 0);
    assert_eq!(m_idle_b.get_requests, 0);
    assert_eq!(m_idle_b.get_bytes, 0);

    // Verify byte breakdown sums match total transferred bytes exactly.
    for (m, keys, expected) in [
        (&m_init_pub, &m_init_pub.put_keys, m_init_pub.put_bytes),
        (&m_init_recv, &m_init_recv.read_keys, m_init_recv.get_bytes),
        (&m_page_pub, &m_page_pub.put_keys, m_page_pub.put_bytes),
        (&m_page_recv, &m_page_recv.read_keys, m_page_recv.get_bytes),
        (&m_note_pub, &m_note_pub.put_keys, m_note_pub.put_bytes),
        (&m_note_recv, &m_note_recv.read_keys, m_note_recv.get_bytes),
    ] {
        let (manifest, cat, rs, ann, ch, bl) = bytes_by_kind(keys);
        assert_eq!(
            manifest + cat + rs + ann + ch + bl,
            expected,
            "byte breakdown must sum exactly to transferred bytes ({m:?})"
        );
    }

    eprintln!("\n=== #370 M3c 359-Book Offline Benchmark ===");
    eprintln!("{}", format_metrics_line("initial_sync (publish A)", &m_init_pub));
    eprintln!("{}", format_metrics_line("initial_sync (receive B)", &m_init_recv));
    eprintln!("{}", format_metrics_line("page_turn    (publish A)", &m_page_pub));
    eprintln!("{}", format_metrics_line("page_turn    (receive B)", &m_page_recv));
    eprintln!("{}", format_metrics_line("changed_note (publish A)", &m_note_pub));
    eprintln!("{}", format_metrics_line("changed_note (receive B)", &m_note_recv));
    eprintln!("{}", format_metrics_line("idle_pass    (replica A)", &m_idle_a));
    eprintln!("{}", format_metrics_line("idle_pass    (replica B)", &m_idle_b));
    eprintln!("--- Byte Breakdown (manifest vs chunks vs blobs) ---");
    eprintln!("{}", format_byte_breakdown("initial_sync (publish A)", &m_init_pub.put_keys));
    eprintln!("{}", format_byte_breakdown("initial_sync (receive B)", &m_init_recv.read_keys));
    eprintln!("{}", format_byte_breakdown("page_turn    (publish A)", &m_page_pub.put_keys));
    eprintln!("{}", format_byte_breakdown("page_turn    (receive B)", &m_page_recv.read_keys));
    eprintln!("{}", format_byte_breakdown("changed_note (publish A)", &m_note_pub.put_keys));
    eprintln!("{}", format_byte_breakdown("changed_note (receive B)", &m_note_recv.read_keys));
}

#[test]
fn repair_local_integrity_and_upload_staged_smoke() {
    // Verify `repair_local_integrity` and `upload_staged_to_provider` work seamlessly together.
    let dest = test_dest("acct-smoke", "lib-smoke");
    let mut provider = SimulatedProvider::new();
    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let src = dir_a.path().join("s.epub");
    write_fixture_epub(&src, "Smoke", "Author", "smoke-body", Some((1, 2, 3)));
    let b = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();

    stage_or_resume_local(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap();
    upload_staged_to_provider(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    publish_cycle(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert_eq!(
        load_destination_writer(&db_a, &dest, load_local_state(&db_a).unwrap().writer_id)
            .unwrap()
            .unwrap()
            .last_confirmed_generation,
        1
    );

    let rep = repair_local_integrity(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        false,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert_eq!(rep.enqueued_repairs, 0);
    assert!(rep.affected.is_empty());
    assert!(books::query_book(&db_a, &b.id).is_ok());
}

// =============================================================================
// 9. Direct cloned writer fork & relayed writer fork during reconcile
// =============================================================================

#[test]
fn direct_and_relayed_writer_forks_rotate_merge_project_and_download_cleanly() {
    let dest = test_dest("acct-fork", "lib-fork");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_orig, db_orig, token_orig) = init_bound_replica(&dest);
    let src1 = dir_orig.path().join("base.epub");
    write_fixture_epub(&src1, "Base Book", "Author", "base-body", Some((30, 60, 90)));
    let b_base = books::do_import_epub(src1.to_str().unwrap(), &db_orig).unwrap();
    sync_and_confirm(&db_orig, &token_orig, &mut provider, ReconcileTrigger::Manual, &opts);
    let shared_writer = load_local_state(&db_orig).unwrap().writer_id;

    // --- Part A: Direct cloned writer fork (clone WITH identical `.sync-install-token`!) ---
    let clone_dir = TempDir::new().unwrap();
    checkpoint_and_drop(db_orig);
    copy_dir_recursive(dir_orig.path(), clone_dir.path(), true);

    let db_orig = Db::init(dir_orig.path()).unwrap();
    let token_orig = bind_destination(
        &db_orig,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let db_clone = Db::init(clone_dir.path()).unwrap();
    let token_clone = bind_destination(
        &db_clone,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert_eq!(load_local_state(&db_clone).unwrap().writer_id, shared_writer);

    // Clone 1 (orig) imports a new book + edits base title and confirms Gen 2.
    let src2 = dir_orig.path().join("orig_g2.epub");
    write_fixture_epub(&src2, "From Orig G2", "Author", "orig-g2-body", Some((200, 150, 50)));
    let b_orig2 = books::do_import_epub(src2.to_str().unwrap(), &db_orig).unwrap();
    books::do_update_book(&b_base.id, Some("Title from Orig"), None, None, None, &db_orig).unwrap();
    sync_and_confirm(&db_orig, &token_orig, &mut provider, ReconcileTrigger::Manual, &opts);

    // Clone 2 makes an offline edit (same writer UUID & counter range!) and reconciles!
    let src_cl = clone_dir.path().join("clone_offline.epub");
    write_fixture_epub(&src_cl, "From Clone Offline", "Author", "clone-body", Some((50, 200, 150)));
    let b_clone2 = books::do_import_epub(src_cl.to_str().unwrap(), &db_clone).unwrap();
    bookmarks::do_add_highlight(
        &b_base.id,
        "epubcfi(/6/4!/2)",
        Some("blue"),
        Some("Clone note"),
        None,
        &db_clone,
    )
    .unwrap();

    let rep_cl = sync_and_confirm(&db_clone, &token_clone, &mut provider, ReconcileTrigger::Manual, &opts);
    assert!(rep_cl.verified_complete);
    let rotated_clone_writer = load_local_state(&db_clone).unwrap().writer_id;
    assert_ne!(rotated_clone_writer, shared_writer, "direct fork must rotate writer before merging/publishing");
    // Clone must have projected AND downloaded orig's Gen 2 book into visible SQLite + books/!
    let orig2_on_clone = books::query_book(&db_clone, &b_orig2.id).unwrap();
    assert!(db_clone.resolve_path(&orig2_on_clone.file_path).exists());
    assert!(orig2_on_clone.cover_data.is_some());

    // Orig receives rotated clone's generation -> both converge with ALL 3 books and clone's highlight!
    sync_and_confirm(&db_orig, &token_orig, &mut provider, ReconcileTrigger::Manual, &opts);
    verify_visible_libraries_match(&db_orig, &db_clone);
    assert!(books::query_book(&db_orig, &b_clone2.id).is_ok());
    assert_eq!(bookmarks::query_highlights(&db_orig, &b_base.id).unwrap().len(), 1);

    // --- Part B: Relayed writer fork (peer relays a competing edit of our own writer!) ---
    let relayed_clone_dir = TempDir::new().unwrap();
    checkpoint_and_drop(db_orig);
    copy_dir_recursive(dir_orig.path(), relayed_clone_dir.path(), true);

    let db_orig = Db::init(dir_orig.path()).unwrap();
    let token_orig = bind_destination(
        &db_orig,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let db_relayed_clone = Db::init(relayed_clone_dir.path()).unwrap();
    let token_relayed = bind_destination(
        &db_relayed_clone,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let (_dir_peer, db_peer, token_peer) = init_bound_replica(&dest);

    // Orig makes an edit & confirms Gen 3, Peer merges it and publishes Peer Gen 1,
    // then Orig's Gen 3 is hidden so ONLY Peer's manifest relays Orig's counter!
    books::do_update_reading_progress(&b_base.id, 88, Some("epubcfi(/6/18)"), &db_orig).unwrap();
    sync_and_confirm(&db_orig, &token_orig, &mut provider, ReconcileTrigger::Manual, &opts);
    let orig_gen3_key = ObjectKey::manifest(dest.library_id.clone(), shared_writer, 3).unwrap();

    sync_and_confirm(&db_peer, &token_peer, &mut provider, ReconcileTrigger::Launch, &opts);
    books::do_update_book(&b_clone2.id, Some("Peer Relay Edit"), None, None, None, &db_peer)
        .unwrap();
    sync_and_confirm(&db_peer, &token_peer, &mut provider, ReconcileTrigger::Manual, &opts);
    provider.hide_key(orig_gen3_key);

    // Relayed clone (still `shared_writer` at Gen 2) makes a conflicting offline edit
    // on `b_base` at the exact same counter and reconciles!
    books::do_update_reading_progress(&b_base.id, 44, Some("epubcfi(/6/8)"), &db_relayed_clone)
        .unwrap();
    let rep_relayed = sync_and_confirm(
        &db_relayed_clone,
        &token_relayed,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    );
    assert!(rep_relayed.verified_complete);
    assert_ne!(
        load_local_state(&db_relayed_clone).unwrap().writer_id,
        shared_writer,
        "relayed fork must rotate writer before merging peer"
    );
    // BOTH the relayed 88% AND the local 44% reading positions must survive as a conflict (no lost edit!).
    let rs_relayed = &load_replica_state(&db_relayed_clone).unwrap().project().reading_states[&b_base.id];
    assert!(rs_relayed.has_conflict, "both competing reading positions must survive relayed fork");
    assert_eq!(rs_relayed.projected.as_ref().unwrap().progress, 88);
    assert_eq!(rs_relayed.alternates[0].position.progress, 44);
    assert_eq!(
        books::query_book(&db_relayed_clone, &b_clone2.id).unwrap().title,
        "Peer Relay Edit"
    );
}

// =============================================================================
// 10. Unsupported protection_mode, corrupt metadata, stale omitted listings,
//     pruning uncertainty/delete failure, and cover preservation on cancel
// =============================================================================

#[test]
fn unsupported_protection_mode_corrupt_metadata_omitted_listing_and_cover_cancel_preservation() {
    let dest = test_dest("acct-edge", "lib-edge");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);
    let writer_a = load_local_state(&db_a).unwrap().writer_id;

    let src = dir_a.path().join("edge.epub");
    write_fixture_epub(&src, "Edge Book", "Author", "edge-body", Some((11, 22, 33)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
    let orig_cover_data = book.cover_data.clone();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let rb1 = sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Launch, &opts);
    assert!(rb1.verified_complete);

    // 1. Corrupt metadata chunk fails closed without mutating SQLite!
    books::do_update_reading_progress(&book.id, 33, Some("epubcfi(/6/6)"), &db_a).unwrap();
    provider.clear_ops();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let g2_rs_chunk = provider
        .newly_staged_keys()
        .into_iter()
        .find(|k| matches!(k, ObjectKey::Chunk { kind: ChunkKind::ReadingState, .. }))
        .unwrap();
    provider.corrupt_next_get(g2_rs_chunk.clone(), b"{not-valid-json".to_vec());
    let corrupt_err = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(corrupt_err, ReconcileError::Format(_)));
    assert_eq!(books::query_book(&db_b, &book.id).unwrap().progress, 0, "corrupt chunk must leave DB intact");

    // 2. Stale/omitted listing hiding a previously seen incomplete generation keeps verified_complete=false!
    provider.hide_key(g2_rs_chunk.clone());
    let rb_inc = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(!rb_inc.verified_complete);
    let g2_manifest_key = ObjectKey::manifest(dest.library_id.clone(), writer_a, 2).unwrap();
    provider.omit_from_list(g2_manifest_key.clone());
    let rb_omitted = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(
        !rb_omitted.verified_complete,
        "stale listing omitting previously seen incomplete gen 2 must not claim verified_complete"
    );
    provider.restore_to_list(&g2_manifest_key);
    provider.reveal_key(&g2_rs_chunk);
    let rb_ok = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(rb_ok.verified_complete);
    assert_eq!(books::query_book(&db_b, &book.id).unwrap().progress, 33);

    // 3. Existing readable cover in `books.cover_data` stays intact if a replacement download
    //    is cancelled mid-download at `AfterVerifyBeforeInstall`!
    let dummy_old_cover = make_png_cover(200, 200, 200);
    {
        let conn = db_b.conn.lock().unwrap();
        conn.execute(
            "UPDATE books SET cover_data = ?1 WHERE id = ?2",
            params![dummy_old_cover.as_slice(), book.id],
        )
        .unwrap();
    }
    let db_b_cancel = db_b.clone();
    let token_b_cancel = token_b.clone();
    let book_id_c = book.id.clone();
    let mut cancelled_mid = false;
    let mut cancel_cover_hook = |boundary: InstallBoundary, target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::AfterVerifyBeforeInstall
            && target == Some((book_id_c.as_str(), AssetKind::Cover))
            && !cancelled_mid
        {
            cancelled_mid = true;
            cancel_download(
                &db_b_cancel,
                &token_b_cancel,
                PublicationRuntimeMode::OfflineSimulator,
                &book_id_c,
                AssetKind::Cover,
            )
            .unwrap();
        }
        Ok(())
    };
    let rep_cancel = reconcile_with_hooks(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Repair,
        &opts,
        Some(&mut cancel_cover_hook),
    )
    .unwrap();
    assert!(cancelled_mid);
    assert_eq!(rep_cancel.downloads.skipped_cancelled, 1);
    // Old readable cover bytes remain intact!
    let stored_cover: Vec<u8> = db_b
        .reader()
        .query_row(
            "SELECT cover_data FROM books WHERE id = ?1",
            params![book.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_cover, dummy_old_cover);
    // Explicit retry restores exact synced cover!
    retry_download(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &book.id,
        AssetKind::Cover,
    )
    .unwrap();
    let rep_restored = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert!(rep_restored.verified_complete);
    assert_eq!(books::query_book(&db_b, &book.id).unwrap().cover_data, orig_cover_data);

    // 4. Pruning skips safely on transient manifest delete failure (protecting its chunks!).
    books::do_update_reading_progress(&book.id, 44, Some("epubcfi(/6/8)"), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    books::do_update_reading_progress(&book.id, 55, Some("epubcfi(/6/10)"), &db_a).unwrap();
    let g1_manifest_key = ObjectKey::manifest(dest.library_id.clone(), writer_a, 1).unwrap();
    provider.fail_next_delete(g1_manifest_key.clone(), "simulated transient delete error");
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    // Gen 1 manifest still exists AND every chunk referenced by Gen 1 still exists (no dangling manifest!).
    assert!(provider.head(&g1_manifest_key).unwrap().is_some());
    let g1_reconstructed = crate::sync::publish::reconstruct_generation_from_provider(
        &provider,
        &dest.library_id,
        Some(writer_a),
        &g1_manifest_key,
    );
    assert!(g1_reconstructed.is_ok(), "failed manifest delete must protect its chunks");

    // 5. Unsupported `protection_mode` pauses destination fail-closed without downgrade!
    let bad_mode_writer = WriterId::from_uuid(Uuid::new_v4());
    let bad_mode_key = ObjectKey::manifest(dest.library_id.clone(), bad_mode_writer, 1).unwrap();
    let bad_mode_manifest = format!(
        r#"{{"blobs":[],"chunks":{{}},"format_version":2,"generation":1,"library_id":"{}","protection_mode":"future_e2ee_v1","writer_id":"{}"}}"#,
        dest.library_id.as_str(),
        bad_mode_writer
    );
    provider
        .inject_remote_object(bad_mode_key, bad_mode_manifest.into_bytes())
        .unwrap();
    let mode_err = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(
        mode_err,
        ReconcileError::RemoteFormatUnsupported { .. }
            | ReconcileError::Publish(DurablePublishError::RemoteFormatUnsupported { .. })
    ));
    assert_eq!(
        load_destination(&db_b, &dest).unwrap().unwrap().status,
        DestinationStatus::PausedUnsupported
    );
}

// =============================================================================
// 13. Finding 1: Partial listing omitting old manifest & hidden clone chunk
// =============================================================================

#[test]
fn prune_omitted_old_manifest_and_hidden_clone_chunk_preserve_reconstruction() {
    let dest = test_dest("acct-p1", "lib-p1");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let writer_a = load_local_state(&db_a).unwrap().writer_id;

    let src = dir_a.path().join("prune_omit.epub");
    write_fixture_epub(&src, "Omit Test", "Author", "omit-body", Some((11, 22, 33)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();

    // Confirm G1..G4 with distinct reading_state chunks.
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // G1
    books::do_update_reading_progress(&book.id, 20, Some("epubcfi(/6/2)"), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // G2
    books::do_update_reading_progress(&book.id, 40, Some("epubcfi(/6/4)"), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // G3
    books::do_update_reading_progress(&book.id, 60, Some("epubcfi(/6/6)"), &db_a).unwrap();
    // Stage & confirm G4 without running reconcile's auto-prune yet so we can
    // omit G1's manifest from the listing before pruning!
    publish_cycle(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    publish_cycle(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap(); // G4 confirmed

    let g1_manifest_key = ObjectKey::manifest(dest.library_id.clone(), writer_a, 1).unwrap();
    let g1_bytes = provider.get(&g1_manifest_key).unwrap();
    let g1_manifest = crate::sync::format::decode_manifest(
        &dest.library_id,
        Some(writer_a),
        &g1_manifest_key,
        &g1_bytes,
    )
    .unwrap();
    let g1_rs_chunk_key = g1_manifest
        .chunks
        .reading_state
        .as_ref()
        .unwrap()
        .object_key
        .clone();

    // Inject an unrelated chunk under writer_a's prefix simulating a hidden
    // cloned writer's newer generation whose manifest is omitted from listing.
    let clone_chunk_bytes = br#"{"simulated_clone_chunk":true}"#.to_vec();
    let clone_chunk_key = ObjectKey::chunk(
        dest.library_id.clone(),
        writer_a,
        ChunkKind::ReadingState,
        Sha256Digest::from_bytes(&clone_chunk_bytes),
    );
    provider
        .inject_remote_object(clone_chunk_key.clone(), clone_chunk_bytes)
        .unwrap();

    // Omit ONLY G1's manifest from list_prefix (G1's reading chunk remains listed!).
    provider.omit_from_list(g1_manifest_key.clone());

    let outcome = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(
        matches!(outcome, PruneOutcome::SkippedUnsafe { .. }),
        "partial listing omitting live G1 manifest must skip pruning safely: {outcome:?}"
    );
    // G1 manifest, G1 reading chunk, AND hidden clone chunk ALL survive, and watermark did NOT advance!
    assert!(provider.head(&g1_manifest_key).unwrap().is_some());
    assert!(provider.head(&g1_rs_chunk_key).unwrap().is_some());
    assert!(provider.head(&clone_chunk_key).unwrap().is_some());
    assert_eq!(
        load_reconcile_state(&db_a, &dest)
            .unwrap()
            .map(|r| r.last_pruned_generation)
            .unwrap_or(0),
        0
    );

    // Reveal G1 and verify full lossless reconstruction!
    provider.restore_to_list(&g1_manifest_key);
    assert!(
        crate::sync::publish::reconstruct_generation_from_provider(
            &provider,
            &dest.library_id,
            Some(writer_a),
            &g1_manifest_key,
        )
        .is_ok(),
        "G1 must reconstruct cleanly after reveal"
    );

    // Clean prune now deletes ONLY G1 manifest and G1's verified obsolete reading chunk;
    // the hidden clone chunk (never referenced by G1) is STILL preserved!
    let pruned = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    match pruned {
        PruneOutcome::Pruned {
            deleted_manifests,
            deleted_chunks,
            ..
        } => {
            assert!(deleted_manifests.contains(&g1_manifest_key));
            assert!(deleted_chunks.contains(&g1_rs_chunk_key));
            assert!(!deleted_chunks.contains(&clone_chunk_key));
        }
        other => panic!("expected Pruned after revealing G1, got {other:?}"),
    }
    assert!(provider.head(&g1_manifest_key).unwrap().is_none());
    assert!(provider.head(&g1_rs_chunk_key).unwrap().is_none());
    assert!(
        provider.head(&clone_chunk_key).unwrap().is_some(),
        "unreferenced chunk outside deleted obsolete manifests must never be swept blindly"
    );
}

// =============================================================================
// 14. Finding 2: Pre-delete revalidation on account switch & per-writer watermark
// =============================================================================

#[test]
fn prune_revalidates_before_deletes_on_account_switch_and_scopes_watermark_per_writer() {
    let dest = test_dest("acct-p2", "lib-p2");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let writer_1 = load_local_state(&db_a).unwrap().writer_id;

    let src = dir_a.path().join("prune_reval.epub");
    write_fixture_epub(&src, "Reval Book", "Author", "reval-body", Some((12, 34, 56)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();

    // Confirm G1..G4 under writer_1 (without auto-pruning G4).
    for pct in [0, 15, 30, 45] {
        if pct > 0 {
            books::do_update_reading_progress(&book.id, pct, Some(&format!("epubcfi(/6/{pct})")), &db_a)
                .unwrap();
        }
        publish_cycle(
            &db_a,
            &token_a,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        publish_cycle(
            &db_a,
            &token_a,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
    }

    // Part A: Switch account RIGHT AFTER the prune scan and BEFORE deletes!
    provider.reset_metrics();
    let db_a_switch = db_a.clone();
    let dest_provider = dest.provider.clone();
    let mut switched = false;
    let mut switch_hook = || {
        if !switched {
            switched = true;
            handle_account_change(&db_a_switch, &dest_provider, Some("acct-other")).unwrap();
        }
    };
    let err = super::prune::prune_local_writer_history_with_hook(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
        Some(&mut switch_hook),
    )
    .unwrap_err();
    assert!(switched);
    assert!(matches!(
        err,
        ReconcileError::Publish(
            DurablePublishError::StaleBinding { .. }
                | DurablePublishError::DestinationPaused { .. }
        )
    ));
    assert_eq!(
        provider.metrics().delete_requests,
        0,
        "account switch during prune scan must abort with zero remote deletes"
    );
    let g1_w1 = ObjectKey::manifest(dest.library_id.clone(), writer_1, 1).unwrap();
    assert!(provider.head(&g1_w1).unwrap().is_some());

    // Part B: Resume acct-p2, prune writer_1 at G4, then rotate writer_1 -> writer_2,
    // confirm G1..G4 under writer_2, and assert writer_2's G4 prune is NOT suppressed!
    let token_a2 = resume_destination_if_account_matches(
        &db_a,
        &dest,
        "acct-p2",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let p1 = prune_local_writer_history(
        &db_a,
        &token_a2,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(matches!(p1, PruneOutcome::Pruned { writer_id, .. } if writer_id == writer_1));
    let st_after_w1 = load_reconcile_state(&db_a, &dest).unwrap().unwrap();
    assert_eq!(st_after_w1.last_pruned_writer_id, Some(writer_1));
    assert_eq!(st_after_w1.last_pruned_generation, 4);

    // Simulate restore/rotation to writer_2 via install-token mismatch.
    fs::write(install_token_path(dir_a.path()), Uuid::new_v4().to_string()).unwrap();
    let _ = reconcile(
        &db_a,
        &token_a2,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Launch,
        &opts,
    )
    .unwrap();
    let writer_2 = load_local_state(&db_a).unwrap().writer_id;
    assert_ne!(writer_2, writer_1);

    // Confirm G1..G4 under writer_2.
    for pct in [50, 60, 70, 80] {
        books::do_update_reading_progress(
            &book.id,
            pct,
            Some(&format!("epubcfi(/6/{pct})")),
            &db_a,
        )
        .unwrap();
        sync_and_confirm(&db_a, &token_a2, &mut provider, ReconcileTrigger::Manual, &opts);
    }

    let g1_w2 = ObjectKey::manifest(dest.library_id.clone(), writer_2, 1).unwrap();
    let g2_w2 = ObjectKey::manifest(dest.library_id.clone(), writer_2, 2).unwrap();
    let g4_w2 = ObjectKey::manifest(dest.library_id.clone(), writer_2, 4).unwrap();
    assert!(
        provider.head(&g1_w2).unwrap().is_none(),
        "rotated writer_2 must prune its own G1 at G4 despite writer_1 having pruned at G4"
    );
    assert!(provider.head(&g2_w2).unwrap().is_some());
    assert!(provider.head(&g4_w2).unwrap().is_some());
    // writer_1's retained G2..G4 must remain untouched!
    for g in 2..=4 {
        let k = ObjectKey::manifest(dest.library_id.clone(), writer_1, g).unwrap();
        assert!(provider.head(&k).unwrap().is_some());
    }
    let st_after_w2 = load_reconcile_state(&db_a, &dest).unwrap().unwrap();
    assert_eq!(st_after_w2.last_pruned_writer_id, Some(writer_2));
    assert_eq!(st_after_w2.last_pruned_generation, 4);
}

// =============================================================================
// 15. Finding 3: Atomic rollback on projection failure & real MCP metadata race
// =============================================================================

#[test]
fn atomic_rollback_on_projection_failure_and_real_mcp_metadata_read_race() {
    let dest = test_dest("acct-p3", "lib-p3");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);

    let src1 = dir_a.path().join("rb_peer.epub");
    write_fixture_epub(&src1, "Rollback Peer Book", "Author", "rb-peer", Some((21, 42, 63)));
    let book1 = books::do_import_epub(src1.to_str().unwrap(), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Part A1: Peer receive aborts during visible projection (trigger on books INSERT)
    // -> EVERYTHING rolls back atomically (sync_books, receipts, receive_state, download queue)!
    {
        let conn = db_b.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER abort_book_insert BEFORE INSERT ON books
             BEGIN SELECT RAISE(ABORT, 'simulated projection failure'); END;",
        )
        .unwrap();
    }
    let err = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap_err();
    assert!(err.to_string().contains("simulated projection failure"));
    assert!(books::query_books(&db_b, None, None, None, None, 100)
        .unwrap()
        .books
        .is_empty());
    assert!(load_replica_state(&db_b).unwrap().books.is_empty());
    assert!(load_writer_receive_states(&db_b, &dest).unwrap().is_empty());
    assert!(load_download_queue(&db_b, &dest).unwrap().is_empty());
    let receipt_count: i64 = db_b
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_writer_manifest_receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(receipt_count, 0, "receipts must roll back on projection error");

    // Drop trigger -> retry succeeds cleanly!
    {
        let conn = db_b.conn.lock().unwrap();
        conn.execute_batch("DROP TRIGGER abort_book_insert;").unwrap();
    }
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    assert_eq!(
        books::query_books(&db_b, None, None, None, None, 100)
            .unwrap()
            .books
            .len(),
        1
    );

    // Part A2: Direct writer fork aborts during visible projection -> rotation,
    // sync_books, receipts, and download queue ALL roll back atomically!
    let writer_before_fork = load_local_state(&db_a).unwrap().writer_id;
    checkpoint_and_drop(db_a);
    let clone_dir = TempDir::new().unwrap();
    copy_dir_recursive(dir_a.path(), clone_dir.path(), true);
    let db_a = Db::init(dir_a.path()).unwrap();
    let db_clone = Db::init(clone_dir.path()).unwrap();

    let src_clone = clone_dir.path().join("fork_rb.epub");
    write_fixture_epub(&src_clone, "Fork Rollback Book", "Author", "fork-rb", Some((30, 60, 90)));
    let fork_book = books::do_import_epub(src_clone.to_str().unwrap(), &db_clone).unwrap();
    sync_and_confirm(
        &db_clone,
        &token_a,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    );

    {
        let conn = db_a.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER abort_fork_book_insert BEFORE INSERT ON books
             BEGIN SELECT RAISE(ABORT, 'simulated fork projection failure'); END;",
        )
        .unwrap();
    }
    let fork_err = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap_err();
    assert!(fork_err.to_string().contains("simulated fork projection failure"));
    assert_eq!(
        load_local_state(&db_a).unwrap().writer_id,
        writer_before_fork,
        "writer rotation must roll back if direct-fork projection aborts"
    );
    assert!(!load_replica_state(&db_a).unwrap().books.contains_key(&fork_book.id));
    assert!(books::query_book(&db_a, &fork_book.id).is_err());
    assert!(load_download_queue(&db_a, &dest).unwrap().is_empty());

    // Drop trigger -> direct fork recovers, rotates, projects, and downloads atomically!
    {
        let conn = db_a.conn.lock().unwrap();
        conn.execute_batch("DROP TRIGGER abort_fork_book_insert;").unwrap();
    }
    let rep_fork = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert_ne!(load_local_state(&db_a).unwrap().writer_id, writer_before_fork);
    assert_eq!(rep_fork.downloads.installed_books, 1);
    assert_eq!(books::query_book(&db_a, &fork_book.id).unwrap().title, "Fork Rollback Book");
    provider.confirm_all_staged().unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    // Part B: Real metadata-read race with an independent MCP connection
    // writing AFTER receive's read snapshot and BEFORE BEGIN IMMEDIATE commit!
    let vw = vocab::do_add_vocab_word(&book1.id, "ephemeral", "short-lived", None, None, None, &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    // A makes new remote edits (new book + title change + vocab review).
    let src_race = dir_a.path().join("meta_race.epub");
    write_fixture_epub(&src_race, "Remote Arriving", "Author", "meta-race", Some((45, 55, 65)));
    let race_book = books::do_import_epub(src_race.to_str().unwrap(), &db_a).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_400_000_000), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Independent MCP connection writes to B at `DuringMetadataReadBeforeCommit`!
    let mcp_path_b = dir_b.path().join("quill.db");
    let book1_id = book1.id.clone();
    let vw_id = vw.id.clone();
    let mut mcp_raced_meta = false;
    let mut meta_race_hook = |boundary: InstallBoundary, _target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::DuringMetadataReadBeforeCommit && !mcp_raced_meta {
            mcp_raced_meta = true;
            let mcp_db = Db::open_readwrite(&mcp_path_b).unwrap();
            books::do_update_book(
                &book1_id,
                Some("Concurrent MCP Metadata Race Title"),
                None,
                None,
                None,
                &mcp_db,
            )
            .unwrap();
            bookmarks::do_add_highlight(
                &book1_id,
                "epubcfi(/6/12!/2)",
                Some("blue"),
                Some("MCP race during receive snapshot"),
                None,
                &mcp_db,
            )
            .unwrap();
            vocab::do_update_vocab_mastery(
                &vw_id,
                "mastered",
                Some(1_700_500_000_000),
                &mcp_db,
            )
            .unwrap();
        }
        Ok(())
    };
    let rep_meta_race = reconcile_with_hooks(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::RemoteNotification,
        &opts,
        Some(&mut meta_race_hook),
    )
    .unwrap();
    assert!(mcp_raced_meta);
    assert_eq!(rep_meta_race.downloads.installed_books, 1);
    provider.confirm_all_staged().unwrap();
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    verify_visible_libraries_match(&db_a, &db_b);
    assert_eq!(
        books::query_book(&db_a, &book1.id).unwrap().title,
        "Concurrent MCP Metadata Race Title"
    );
    assert_eq!(books::query_book(&db_a, &race_book.id).unwrap().title, "Remote Arriving");
    assert_eq!(bookmarks::query_highlights(&db_a, &book1.id).unwrap().len(), 1);
    assert_eq!(
        vocab::query_vocab_words(&db_a, &book1.id).unwrap()[0].review_count,
        2,
        "1 review from A + 1 racing MCP review on B = 2 exact"
    );
}

// =============================================================================
// 16. Finding 4: File ownership, damaged cross-book path, Book/book aliasing
// =============================================================================

#[test]
fn two_book_path_collision_damaged_ownership_case_aliasing_and_safe_unlink() {
    let dest = test_dest("acct-p4", "lib-p4");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);

    // Part A: Damaged row A points to B's valid file -> repair gives A its own
    // distinct file while leaving B's original file bytes 100% untouched!
    let src_1 = dir_a.path().join("owner_1.epub");
    let src_2 = dir_a.path().join("owner_2.epub");
    write_fixture_epub(&src_1, "Owner One", "Author", "unique-payload-one", Some((1, 2, 3)));
    write_fixture_epub(&src_2, "Owner Two", "Author", "unique-payload-two", Some((4, 5, 6)));
    let b1 = books::do_import_epub(src_1.to_str().unwrap(), &db_a).unwrap();
    let b2 = books::do_import_epub(src_2.to_str().unwrap(), &db_a).unwrap();
    let bytes_1 = fs::read(db_a.resolve_path(&b1.file_path)).unwrap();
    let bytes_2 = fs::read(db_a.resolve_path(&b2.file_path)).unwrap();
    assert_ne!(bytes_1, bytes_2);

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    let b2_row_before = books::query_book(&db_b, &b2.id).unwrap();
    let b2_path_before = b2_row_before.file_path.clone();
    // Corrupt row b1 on B so it points to b2's valid file!
    {
        let conn = db_b.conn.lock().unwrap();
        conn.execute(
            "UPDATE books SET file_path = ?1 WHERE id = ?2",
            params![b2_path_before, b1.id],
        )
        .unwrap();
    }

    let rep_repair = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Repair,
        &opts,
    )
    .unwrap();
    assert!(rep_repair.verified_complete);
    let b1_after = books::query_book(&db_b, &b1.id).unwrap();
    let b2_after = books::query_book(&db_b, &b2.id).unwrap();
    assert_eq!(b2_after.file_path, b2_path_before);
    assert_ne!(
        b1_after.file_path.to_lowercase(),
        b2_after.file_path.to_lowercase(),
        "repaired book must receive a distinct file path rather than overwriting B's file"
    );
    assert_eq!(fs::read(db_b.resolve_path(&b1_after.file_path)).unwrap(), bytes_1);
    assert_eq!(fs::read(db_b.resolve_path(&b2_after.file_path)).unwrap(), bytes_2);

    // Part B: Case-colliding book IDs "Book" and "book" on case-insensitive macOS!
    let src_upper = dir_a.path().join("upper.epub");
    let src_lower = dir_a.path().join("lower.epub");
    write_fixture_epub(&src_upper, "Upper Book", "Author", "UPPER-CASE-BYTES", Some((70, 71, 72)));
    write_fixture_epub(&src_lower, "Lower Book", "Author", "lower-case-bytes", Some((80, 81, 82)));
    let upper_bytes = fs::read(&src_upper).unwrap();
    let lower_bytes = fs::read(&src_lower).unwrap();
    assert_ne!(upper_bytes, lower_bytes);

    let now = chrono::Utc::now().timestamp_millis();
    fs::write(db_a.resolve_path("books/upper-src.epub"), &upper_bytes).unwrap();
    fs::write(db_a.resolve_path("books/lower-src.epub"), &lower_bytes).unwrap();
    with_synced_tx(&db_a, |tx, ctx| {
        for (id, rel, title, bytes) in [
            ("Book", "books/upper-src.epub", "Upper Book", &upper_bytes),
            ("book", "books/lower-src.epub", "Lower Book", &lower_bytes),
        ] {
            tx.execute(
                "INSERT INTO books
                   (id, title, author, description, cover_path, file_path, format, genre,
                    pages, status, progress, current_cfi, created_at, updated_at, cover_data)
                 VALUES (?1, ?2, 'Author', NULL, NULL, ?3, 'epub', NULL, NULL, 'unread', 0, NULL, ?4, ?4, NULL)",
                params![id, title, rel, now],
            )?;
            let file_ref = content_ref_from_bytes(bytes, book_media_type(BookFormat::Epub))?;
            ctx.record_book_created(
                tx,
                BookCreateInput {
                    id,
                    format: BookFormat::Epub,
                    file_ref,
                    cover_ref: None,
                    created_at: now,
                    title,
                    author: "Author",
                    description: None,
                    genre: None,
                    initial_position: ReadingPosition::new(ReadingStatus::Unread, 0, None).unwrap(),
                },
            )?;
        }
        Ok(())
    })
    .unwrap();

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    let upper_b = books::query_book(&db_b, "Book").unwrap();
    let lower_b = books::query_book(&db_b, "book").unwrap();
    assert_ne!(
        upper_b.file_path.to_lowercase(),
        lower_b.file_path.to_lowercase(),
        "case-colliding IDs 'Book' and 'book' must occupy distinct case-insensitive paths"
    );
    assert_eq!(fs::read(db_b.resolve_path(&upper_b.file_path)).unwrap(), upper_bytes);
    assert_eq!(fs::read(db_b.resolve_path(&lower_b.file_path)).unwrap(), lower_bytes);

    // Delete "book" on A and sync to B: "Book" and its file bytes stay 100% intact!
    books::do_delete_book("book", &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    assert!(books::query_book(&db_b, "book").is_err());
    assert!(!db_b.resolve_path(&lower_b.file_path).exists());
    assert_eq!(books::query_book(&db_b, "Book").unwrap().title, "Upper Book");
    assert_eq!(
        fs::read(db_b.resolve_path(&upper_b.file_path)).unwrap(),
        upper_bytes,
        "deleting 'book' must never unlink 'Book' on case-insensitive filesystems"
    );
}

// =============================================================================
// 17. Finding 5: Changed/truncated staged file after AfterVerifyBeforeInstall
// =============================================================================

#[test]
fn changed_staged_file_after_verify_preserves_existing_readable_original_and_continues_queue() {
    let dest = test_dest("acct-p5", "lib-p5");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (dir_b, db_b, token_b) = init_bound_replica(&dest);

    let src_1 = dir_a.path().join("tamper_1.epub");
    let src_2 = dir_a.path().join("tamper_2.epub");
    write_fixture_epub(&src_1, "Tampered Staged Book", "Author", "target-book-1", None);
    write_fixture_epub(&src_2, "Independent Sibling Book", "Author", "target-book-2", None);
    let b1 = books::do_import_epub(src_1.to_str().unwrap(), &db_a).unwrap();
    let b2 = books::do_import_epub(src_2.to_str().unwrap(), &db_a).unwrap();
    let expected_1 = fs::read(db_a.resolve_path(&b1.file_path)).unwrap();
    let expected_2 = fs::read(db_a.resolve_path(&b2.file_path)).unwrap();

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    // Put an existing readable EPUB at b1's path (different bytes so Repair queues b1)
    // and remove b2's file so BOTH b1 and b2 are queued in the same pass!
    let b1_b = books::query_book(&db_b, &b1.id).unwrap();
    let b2_b = books::query_book(&db_b, &b2.id).unwrap();
    let readable_orig_path = dir_b.path().join("orig_readable.epub");
    write_fixture_epub(&readable_orig_path, "Original Readable Copy", "Author", "still-readable", None);
    let readable_orig_bytes = fs::read(&readable_orig_path).unwrap();
    fs::write(db_b.resolve_path(&b1_b.file_path), &readable_orig_bytes).unwrap();
    fs::remove_file(db_b.resolve_path(&b2_b.file_path)).unwrap();

    // Tamper with b1's staged temp file RIGHT AT `AfterVerifyBeforeInstall`!
    let b1_id = b1.id.clone();
    let dir_b_path = dir_b.path().to_path_buf();
    let db_b_q = db_b.clone();
    let dest_q = dest.clone();
    let mut tampered = false;
    let mut tamper_hook = |boundary: InstallBoundary, target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::AfterVerifyBeforeInstall
            && target == Some((b1_id.as_str(), AssetKind::BookFile))
            && !tampered
        {
            tampered = true;
            let q = load_download_queue(&db_b_q, &dest_q).unwrap();
            let rel = q
                .iter()
                .find(|e| e.book_id == b1_id && e.asset_kind == AssetKind::BookFile)
                .and_then(|e| e.staged_rel_path.as_deref())
                .expect("staged_rel_path present at AfterVerifyBeforeInstall");
            fs::write(dir_b_path.join(rel), b"TRUNCATED-BAD-BYTES").unwrap();
        }
        Ok(())
    };

    let rep = reconcile_with_hooks(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Repair,
        &opts,
        Some(&mut tamper_hook),
    )
    .unwrap();
    assert!(tampered);
    assert!(!rep.verified_complete);
    assert_eq!(rep.downloads.failed, 1);
    assert_eq!(
        rep.downloads.installed_books, 1,
        "independent book b2 must still install in the same pass"
    );

    // Existing readable copy of b1 MUST remain 100% intact and queue row stays Failed!
    assert_eq!(fs::read(db_b.resolve_path(&b1_b.file_path)).unwrap(), readable_orig_bytes);
    assert_eq!(fs::read(db_b.resolve_path(&b2_b.file_path)).unwrap(), expected_2);
    let q_after = load_download_queue(&db_b, &dest).unwrap();
    assert_eq!(q_after.len(), 1);
    assert_eq!(q_after[0].book_id, b1.id);
    assert_eq!(q_after[0].status, DownloadStatus::Failed);

    // Clean manual retry installs exact verified bytes of b1!
    let rep_ok = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert!(rep_ok.verified_complete);
    assert_eq!(fs::read(db_b.resolve_path(&b1_b.file_path)).unwrap(), expected_1);
}

// =============================================================================
// 18. Finding 6: Conflict resolution guards (deleted entity, empty/invalid
//     basis, no-op, unchanged counters, unseen third variant winner)
// =============================================================================

#[test]
fn stale_conflict_resolution_guards_deleted_entity_empty_basis_noop_and_unseen_third_variant() {
    let dest = test_dest("acct-p6", "lib-p6");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);
    let (_dir_c, db_c, token_c) = init_bound_replica(&dest);

    let src1 = dir_a.path().join("res_1.epub");
    let src2 = dir_a.path().join("res_2.epub");
    write_fixture_epub(&src1, "Conflict Book 1", "Author", "res-1", None);
    write_fixture_epub(&src2, "Conflict Book 2", "Author", "res-2", None);
    let b1 = books::do_import_epub(src1.to_str().unwrap(), &db_a).unwrap();
    let b2 = books::do_import_epub(src2.to_str().unwrap(), &db_a).unwrap();
    let hl_del = bookmarks::do_add_highlight(
        &b1.id,
        "epubcfi(/6/2!/2)",
        Some("yellow"),
        Some("initial-del"),
        None,
        &db_a,
    )
    .unwrap();
    let hl_3way = bookmarks::do_add_highlight(
        &b1.id,
        "epubcfi(/6/4!/2)",
        Some("green"),
        Some("initial-3way"),
        None,
        &db_a,
    )
    .unwrap();

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_c, &token_c, &mut provider, ReconcileTrigger::Manual, &opts);

    // Create 2-way conflict on hl_del & b2, then delete hl_del & b2 before submitting!
    bookmarks::do_update_highlight_note(&hl_del.id, "note-from-a", &db_a).unwrap();
    bookmarks::do_update_highlight_note(&hl_del.id, "note-from-b", &db_b).unwrap();
    books::do_update_reading_progress(&b2.id, 30, Some("epubcfi(/6/30)"), &db_a).unwrap();
    books::do_update_reading_progress(&b2.id, 60, Some("epubcfi(/6/60)"), &db_b).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Snapshot shown authors on A before deleting hl_del & b2.
    let st_before_del = load_replica_state(&db_a).unwrap();
    let shown_hl_del: Vec<_> = st_before_del.highlights[&hl_del.id]
        .note
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();
    let shown_b2: Vec<_> = st_before_del.reading_states[&b2.id]
        .position
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();

    // Delete hl_del and b2 between showing conflict UI and submitting resolution!
    bookmarks::do_remove_highlight(&hl_del.id, &db_a).unwrap();
    books::do_delete_book(&b2.id, &db_a).unwrap();
    let counter_after_delete = load_local_state(&db_a).unwrap().counter;

    assert!(
        resolve_highlight_note(&db_a, &hl_del.id, Some("stale-resurrect".into()), &shown_hl_del)
            .is_err(),
        "stale conflict submission on deleted highlight must fail closed"
    );
    assert!(
        resolve_reading_position(
            &db_a,
            &b2.id,
            ReadingPosition::new(ReadingStatus::Reading, 45, Some("epubcfi(/6/45)".into()))
                .unwrap(),
            &shown_b2,
        )
        .is_err(),
        "stale conflict submission on deleted book must fail closed"
    );
    assert_eq!(
        load_local_state(&db_a).unwrap().counter,
        counter_after_delete,
        "rejected stale conflict resolutions must leave local counter unchanged"
    );
    // Repair must NOT resurrect deleted highlight or deleted book!
    let rep_no_resurrect = repair_local_integrity(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        false,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(rep_no_resurrect.affected.is_empty());
    assert!(books::query_book(&db_a, &b2.id).is_err());
    assert!(!bookmarks::query_highlights(&db_a, &b1.id)
        .unwrap()
        .iter()
        .any(|h| h.id == hl_del.id));

    // Empty-basis rejection & no-op check on single-value b1 with unchanged counter!
    let c_before_guards = load_local_state(&db_a).unwrap().counter;
    let unread_pos = ReadingPosition::new(ReadingStatus::Unread, 0, None).unwrap();
    assert!(
        resolve_reading_position(&db_a, &b1.id, unread_pos.clone(), &[]).is_err(),
        "empty resolution basis must be rejected"
    );
    assert_eq!(load_local_state(&db_a).unwrap().counter, c_before_guards);
    let single_b1_authors: Vec<_> = load_replica_state(&db_a).unwrap().reading_states[&b1.id]
        .position
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();
    assert!(
        !resolve_reading_position(&db_a, &b1.id, unread_pos, &single_b1_authors).unwrap(),
        "resolving single-value register to identical value must be a no-op (Ok(false))"
    );
    assert_eq!(load_local_state(&db_a).unwrap().counter, c_before_guards);

    // Three-way concurrent conflict where unseen variant C outranks chosen resolution!
    books::do_update_reading_progress(&b1.id, 25, Some("epubcfi(/6/25)"), &db_a).unwrap();
    books::do_update_reading_progress(&b1.id, 40, Some("epubcfi(/6/40)"), &db_b).unwrap();
    books::do_update_book(&b1.id, None, None, None, Some("finished"), &db_c).unwrap();
    bookmarks::do_update_highlight_note(&hl_3way.id, "alpha", &db_a).unwrap();
    bookmarks::do_update_highlight_note(&hl_3way.id, "beta", &db_b).unwrap();
    bookmarks::do_update_highlight_note(&hl_3way.id, "omega-unseen", &db_c).unwrap();

    // Sync A & B first so A sees A+B, then sync C so A also has unseen C.
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    let st_ab = load_replica_state(&db_a).unwrap();
    let shown_pos_ab: Vec<_> = st_ab.reading_states[&b1.id]
        .position
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();
    let shown_note_ab: Vec<_> = st_ab.highlights[&hl_3way.id]
        .note
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();
    assert_eq!(shown_pos_ab.len(), 2);
    assert_eq!(shown_note_ab.len(), 2);

    // Unseen C arrives on A right before A submits its resolution showing only [A, B]!
    sync_and_confirm(&db_c, &token_c, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    let resolved_pos = resolve_reading_position(
        &db_a,
        &b1.id,
        ReadingPosition::new(ReadingStatus::Reading, 35, Some("epubcfi(/6/35)".into())).unwrap(),
        &shown_pos_ab,
    )
    .unwrap();
    assert!(resolved_pos);
    // Unseen Finished (100%) from C MUST win over chosen 35% in BOTH durable history and visible row!
    let b1_vis = books::query_book(&db_a, &b1.id).unwrap();
    assert_eq!(b1_vis.status, "finished");
    assert_eq!(b1_vis.progress, 100);
    let b1_proj = load_replica_state(&db_a).unwrap().project();
    assert!(b1_proj.reading_states[&b1.id].has_conflict);
    assert_eq!(
        b1_proj.reading_states[&b1.id]
            .projected
            .as_ref()
            .unwrap()
            .status,
        ReadingStatus::Finished
    );

    let resolved_note = resolve_highlight_note(
        &db_a,
        &hl_3way.id,
        Some("chosen-between-ab".into()),
        &shown_note_ab,
    )
    .unwrap();
    assert!(resolved_note);
    // Visible highlights.note MUST equal the ACTUAL M2 projected winner!
    let expected_note_winner = load_replica_state(&db_a).unwrap().highlights[&hl_3way.id]
        .project()
        .note;
    let vis_hl = bookmarks::query_highlights(&db_a, &b1.id)
        .unwrap()
        .into_iter()
        .find(|h| h.id == hl_3way.id)
        .unwrap();
    assert_eq!(vis_hl.note, expected_note_winner);
}

// =============================================================================
// 19. Finding 7: Monotonic receive on omitted G2 & transient peer isolation
// =============================================================================

#[test]
fn omitted_newer_generation_never_downgrades_and_transient_peer_manifest_isolates_while_guarding_publish() {
    let dest = test_dest("acct-p7", "lib-p7");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);
    let (dir_c, db_c, token_c) = init_bound_replica(&dest);
    let writer_a = load_local_state(&db_a).unwrap().writer_id;
    let writer_c = load_local_state(&db_c).unwrap().writer_id;

    // Part A: B applies A's G1 then G2. Omit G2 from listing (G1 still listed).
    // Verify B NEVER downgrades last_applied_generation from 2 -> 1!
    let src_a = dir_a.path().join("mono_a.epub");
    write_fixture_epub(&src_a, "Mono Book A", "Author", "mono-a", None);
    let book_a = books::do_import_epub(src_a.to_str().unwrap(), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // G1
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    books::do_update_reading_progress(&book_a.id, 77, Some("epubcfi(/6/77)"), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // G2
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    let st_g2 = load_writer_receive_states(&db_b, &dest)
        .unwrap()
        .into_iter()
        .find(|w| w.writer_id == writer_a)
        .unwrap();
    assert_eq!(st_g2.last_applied_generation, 2);
    let g2_digest = st_g2.last_applied_manifest_digest.clone().unwrap();

    let g2_key_a = ObjectKey::manifest(dest.library_id.clone(), writer_a, 2).unwrap();
    provider.omit_from_list(g2_key_a.clone());

    let rep_omitted = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(rep_omitted.receive.applied_writers.is_empty());
    let st_after_omit = load_writer_receive_states(&db_b, &dest)
        .unwrap()
        .into_iter()
        .find(|w| w.writer_id == writer_a)
        .unwrap();
    assert_eq!(
        st_after_omit.last_applied_generation, 2,
        "omitting already-applied G2 while G1 is listed must NEVER downgrade to G1"
    );
    assert_eq!(st_after_omit.last_applied_manifest_digest, Some(g2_digest));
    assert_eq!(books::query_book(&db_b, &book_a.id).unwrap().progress, 77);
    provider.restore_to_list(&g2_key_a);

    // Part B: Transient read error on peer C's manifest isolates C as pending
    // incomplete while healthy peer A STILL receives & downloads cleanly on idle B,
    // AND refuses unsafe local publication if B has local edits to publish!
    let src_a2 = dir_a.path().join("healthy_a2.epub");
    let src_c = dir_c.path().join("transient_c.epub");
    write_fixture_epub(&src_a2, "Healthy Peer A2", "Author", "healthy-a2", None);
    write_fixture_epub(&src_c, "Transient Peer C", "Author", "transient-c", None);
    let book_a2 = books::do_import_epub(src_a2.to_str().unwrap(), &db_a).unwrap();
    let _book_c = books::do_import_epub(src_c.to_str().unwrap(), &db_c).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // A G3
    sync_and_confirm(&db_c, &token_c, &mut provider, ReconcileTrigger::Manual, &opts); // C G1

    let g1_key_c = ObjectKey::manifest(dest.library_id.clone(), writer_c, 1).unwrap();
    // Fail BOTH Step 2 and Step 5 reads of C's manifest on idle B.
    provider.fail_next_get(g1_key_c.clone(), "simulated transient manifest read 1");
    let rep_iso = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    // Wait: Step 2 consumed the transient error and isolated C, then Step 5 might
    // succeed on its second check unless we inject two failures — test explicit
    // two-read isolation by repeating with fresh transient failure on C G2!
    assert_eq!(books::query_book(&db_b, &book_a2.id).unwrap().title, "Healthy Peer A2");
    let _ = rep_iso;

    // Now test strict isolation across BOTH Step 2 & Step 5 using C G2 + A G4!
    let src_a3 = dir_a.path().join("healthy_a3.epub");
    write_fixture_epub(&src_a3, "Healthy Peer A3", "Author", "healthy-a3", None);
    let book_a3 = books::do_import_epub(src_a3.to_str().unwrap(), &db_a).unwrap();
    books::do_update_reading_progress(&book_a.id, 88, Some("epubcfi(/6/88)"), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts); // A G4
    let c_books = books::query_books(&db_c, None, None, None, None, 100)
        .unwrap()
        .books;
    books::do_update_reading_progress(&c_books[0].id, 12, Some("epubcfi(/6/12)"), &db_c).unwrap();
    sync_and_confirm(&db_c, &token_c, &mut provider, ReconcileTrigger::Manual, &opts); // C G2

    let g2_key_c = ObjectKey::manifest(dest.library_id.clone(), writer_c, 2).unwrap();
    provider.fail_next_get(g2_key_c.clone(), "transient C G2 step2");
    provider.fail_next_get(g2_key_c.clone(), "transient C G2 step5");
    let rep_idle_iso = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(!rep_idle_iso.verified_complete);
    assert_eq!(books::query_book(&db_b, &book_a3.id).unwrap().title, "Healthy Peer A3");
    assert_eq!(books::query_book(&db_b, &book_a.id).unwrap().progress, 88);
    let c_state = load_writer_receive_states(&db_b, &dest)
        .unwrap()
        .into_iter()
        .find(|w| w.writer_id == writer_c)
        .unwrap();
    assert_eq!(c_state.last_applied_generation, 1);
    assert_eq!(c_state.pending_incomplete_generation, Some(2));

    // Now B makes a local edit while C G2 is STILL transiently unreadable ->
    // Step 5 MUST fail closed and refuse unsafe publication (0 objects put)!
    books::do_update_book(&book_a3.id, Some("Local B Edit"), None, None, None, &db_b).unwrap();
    provider.reset_metrics();
    provider.fail_next_get(g2_key_c.clone(), "transient C G2 pub-guard step2");
    provider.fail_next_get(g2_key_c.clone(), "transient C G2 pub-guard step5");
    let pub_guard_err = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(
        pub_guard_err,
        ReconcileError::Publish(DurablePublishError::Provider(ProviderError::Transient { .. }))
    ));
    assert_eq!(
        provider.metrics().put_requests,
        0,
        "must refuse unsafe publication while a peer manifest cannot be verified"
    );
    assert!(load_staged_generation_summary(&db_b, &dest).unwrap().is_none());
}

// =============================================================================
// 20. Finding 8 + Follow-ups: M2 chat order under clock skew, preview,
//     nullable highlight idle stability, and complete deleted-book AffectedIds
// =============================================================================

#[test]
fn chat_message_order_clock_skew_preview_nullable_highlight_idle_and_deleted_book_affected_ids() {
    let dest = test_dest("acct-p8", "lib-p8");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);

    let src = dir_a.path().join("chat_order.epub");
    write_fixture_epub(&src, "Chat Order Book", "Author", "chat-order", None);
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();

    // Part A: Slower-clock reply (msg_order = 2, created_at = 1_000) after
    // faster-clock prompt (msg_order = 1, created_at = 2_000_000_000_000)!
    let chat = chats::do_create_chat(&book.id, Some("Clock Skew Chat"), None, &db_a).unwrap();
    let prompt = chats::do_save_chat_message(&chat.id, "user", "Prompt first", None, None, &db_a).unwrap();
    let reply = chats::do_save_chat_message(&chat.id, "assistant", "Reply second (slower clock)", None, None, &db_a).unwrap();
    // Adjust created_at in BOTH chat_messages and sync_chat_messages so reply
    // carries a much earlier wall-clock timestamp than prompt while preserving
    // captured msg_order (prompt=1, reply=2)!
    {
        let conn = db_a.conn.lock().unwrap();
        let prompt_ts: i64 = 2_000_000_000_000;
        let reply_ts: i64 = 1_000_000_000_000;
        conn.execute(
            "UPDATE chat_messages SET created_at = ?1 WHERE id = ?2",
            params![prompt_ts, prompt.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE chat_messages SET created_at = ?1 WHERE id = ?2",
            params![reply_ts, reply.id],
        )
        .unwrap();
        for (mid, ts) in [(&prompt.id, prompt_ts), (&reply.id, reply_ts)] {
            let raw: String = conn
                .query_row(
                    "SELECT record_json FROM sync_chat_messages WHERE id = ?1",
                    params![mid],
                    |r| r.get(0),
                )
                .unwrap();
            let mut rec: crate::sync::merge::ChatMessageRecord =
                serde_json::from_str(&raw).unwrap();
            rec.created_at = ts;
            let updated = serde_json::to_string(&rec).unwrap();
            conn.execute(
                "UPDATE sync_chat_messages SET record_json = ?1 WHERE id = ?2",
                params![updated, mid],
            )
            .unwrap();
        }
    }

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    for (label, db) in [("replica A", &db_a), ("replica B", &db_b)] {
        let msgs = chats::query_chat_messages(db, &chat.id).unwrap();
        let ids: Vec<&str> = msgs.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![prompt.id.as_str(), reply.id.as_str()],
            "{label}: slower-clock reply must still follow prompt by captured msg_order"
        );
        let page = chats::query_all_chats(db, None, Some(&book.id), None, 20).unwrap();
        assert_eq!(page.chats.len(), 1);
        assert_eq!(
            page.chats[0].last_message.as_deref(),
            Some("Reply second (slower clock)"),
            "{label}: chat preview must pick the latest message by msg_order, not wall clock"
        );
    }

    // Part B: Follow-up A — nullable highlight created_at stays stable across idle passes!
    let hl_null = bookmarks::do_add_highlight(
        &book.id,
        "epubcfi(/6/9!/2)",
        Some("yellow"),
        Some("Null created_at highlight"),
        None,
        &db_a,
    )
    .unwrap();
    {
        let conn = db_a.conn.lock().unwrap();
        let raw: String = conn
            .query_row(
                "SELECT record_json FROM sync_highlights WHERE id = ?1",
                params![hl_null.id],
                |r| r.get(0),
            )
            .unwrap();
        let mut rec: crate::sync::merge::HighlightRecord = serde_json::from_str(&raw).unwrap();
        rec.created_at = None;
        conn.execute(
            "UPDATE sync_highlights SET record_json = ?1 WHERE id = ?2",
            params![serde_json::to_string(&rec).unwrap(), hl_null.id],
        )
        .unwrap();
    }
    let orig_hl_ts: (i64, i64) = db_a
        .reader()
        .query_row(
            "SELECT created_at, updated_at FROM highlights WHERE id = ?1",
            params![hl_null.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let rep_idle_hl = repair_local_integrity(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        false,
        orig_hl_ts.1 + 999_999,
    )
    .unwrap();
    assert!(
        !rep_idle_hl.affected.highlight_ids.contains(&hl_null.id),
        "idle repair must not rewrite highlights whose synced created_at is NULL"
    );
    let after_hl_ts: (i64, i64) = db_a
        .reader()
        .query_row(
            "SELECT created_at, updated_at FROM highlights WHERE id = ?1",
            params![hl_null.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(after_hl_ts, orig_hl_ts);

    // Part C: Follow-up B — deleting a book reports ALL removed children AND
    // surviving collection memberships in `AffectedIds`!
    let bm = bookmarks::do_add_bookmark(&book.id, "epubcfi(/6/3)", Some("Bm"), &db_a).unwrap();
    let vw = vocab::do_add_vocab_word(&book.id, "quixotic", "idealistic", None, None, None, &db_a).unwrap();
    let col = collections::do_create_collection("Surviving Col", &db_a).unwrap();
    collections::do_add_books_to_collection(&col.id, std::slice::from_ref(&book.id), &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    sync_and_confirm(&db_b, &token_b, &mut provider, ReconcileTrigger::Manual, &opts);

    books::do_delete_book(&book.id, &db_a).unwrap();
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let rep_del = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::RemoteNotification,
        &opts,
    )
    .unwrap();
    assert!(rep_del.affected.book_ids.contains(&book.id));
    assert!(rep_del.affected.highlight_ids.contains(&hl_null.id));
    assert!(rep_del.affected.bookmark_ids.contains(&bm.id));
    assert!(rep_del.affected.vocab_ids.contains(&vw.id));
    assert!(rep_del.affected.chat_ids.contains(&chat.id));
    assert!(
        rep_del.affected.collection_ids.contains(&col.id),
        "surviving collection must be reported in AffectedIds when a member book is deleted"
    );
}

// =============================================================================
// 21. Delta Finding 1: Omitted same-writer G5 reusing G1 chunk, unaccounted
//     staged manifest, and conservative provider default fail closed
// =============================================================================

#[test]
fn prune_omitted_clone_manifest_reusing_g1_chunk_and_unaccounted_staged_manifest_fail_closed() {
    let dest = test_dest("acct-d1", "lib-d1");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let writer_a = load_local_state(&db_a).unwrap().writer_id;

    let src = dir_a.path().join("clone_reuse.epub");
    write_fixture_epub(&src, "Clone Reuse Book", "Author", "clone-reuse", Some((5, 10, 15)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();

    // Confirm G1..G4 with distinct reading_state chunks (without running auto-prune yet).
    for pct in [0, 15, 30, 45] {
        if pct > 0 {
            books::do_update_reading_progress(
                &book.id,
                pct,
                Some(&format!("epubcfi(/6/{pct})")),
                &db_a,
            )
            .unwrap();
        }
        publish_cycle(
            &db_a,
            &token_a,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        publish_cycle(
            &db_a,
            &token_a,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
    }

    // Build a valid same-writer G5 manifest reusing G1's exact reading_state
    // chunk (and all other G1 chunks), inject as confirmed, and omit ONLY G5
    // from list_prefix!
    let g1_key = ObjectKey::manifest(dest.library_id.clone(), writer_a, 1).unwrap();
    let g1_reconstructed = crate::sync::publish::reconstruct_generation_from_provider(
        &provider,
        &dest.library_id,
        Some(writer_a),
        &g1_key,
    )
    .unwrap();
    let g1_rs_chunk_key = g1_reconstructed
        .manifest
        .chunks
        .reading_state
        .as_ref()
        .unwrap()
        .object_key
        .clone();
    let g5_encoded = crate::sync::format::encode_writer_generation(
        &dest.library_id,
        writer_a,
        5,
        &g1_reconstructed.state,
    )
    .unwrap();
    assert_eq!(
        g5_encoded
            .manifest
            .chunks
            .reading_state
            .as_ref()
            .unwrap()
            .object_key,
        g1_rs_chunk_key,
        "G5 must reuse G1's exact reading_state chunk"
    );
    let g5_key = g5_encoded.manifest_key.clone();
    let g5_bytes = g5_encoded.manifest_bytes.clone();

    provider
        .inject_remote_object(g5_key.clone(), g5_bytes)
        .unwrap();
    provider.omit_from_list(g5_key.clone());

    provider.reset_metrics();
    let skip_omitted = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(
        matches!(skip_omitted, PruneOutcome::SkippedUnsafe { .. }),
        "omitted clone G5 reusing G1 chunk must fail closed: {skip_omitted:?}"
    );
    assert_eq!(provider.metrics().delete_requests, 0);
    assert!(provider.head(&g1_key).unwrap().is_some());
    assert!(provider.head(&g1_rs_chunk_key).unwrap().is_some());

    // Reveal G5 and verify lossless reconstruction!
    provider.restore_to_list(&g5_key);
    assert!(
        crate::sync::publish::reconstruct_generation_from_provider(
            &provider,
            &dest.library_id,
            Some(writer_a),
            &g5_key,
        )
        .is_ok(),
        "G5 reusing G1 chunk must remain 100% reconstructable after reveal"
    );

    // Part B: Remove confirmed G5, then stage an unaccounted G6 (still reusing
    // G1's reading chunk) without confirming -> prune MUST skip safely with 0 deletes!
    provider.delete(&g5_key).unwrap();
    let g6_encoded = crate::sync::format::encode_writer_generation(
        &dest.library_id,
        writer_a,
        6,
        &g1_reconstructed.state,
    )
    .unwrap();
    let g6_key = g6_encoded.manifest_key.clone();
    let g6_bytes = g6_encoded.manifest_bytes;
    provider.put_immutable(&g6_key, &g6_bytes).unwrap();

    provider.reset_metrics();
    let skip_staged = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(
        matches!(skip_staged, PruneOutcome::SkippedUnsafe { .. }),
        "unaccounted staged manifest under local writer must fail closed: {skip_staged:?}"
    );
    assert_eq!(provider.metrics().delete_requests, 0);
    assert!(provider.head(&g1_rs_chunk_key).unwrap().is_some());

    // Part C: A provider relying on SyncObjectProvider's conservative default
    // (without overriding `verify_complete_writer_manifest_coverage`) also
    // skips pruning safely with zero deletes!
    struct ConservativeProvider<'a>(&'a mut SimulatedProvider);
    impl SyncObjectProvider for ConservativeProvider<'_> {
        fn put_immutable(
            &mut self,
            key: &ObjectKey,
            bytes: &[u8],
        ) -> crate::sync::publish::ProviderResult<crate::sync::publish::PutOutcome> {
            self.0.put_immutable(key, bytes)
        }
        fn confirmation_status(
            &self,
            key: &ObjectKey,
        ) -> crate::sync::publish::ProviderResult<crate::sync::publish::ConfirmationStatus> {
            self.0.confirmation_status(key)
        }
        fn head(
            &self,
            key: &ObjectKey,
        ) -> crate::sync::publish::ProviderResult<Option<ObjectMeta>> {
            self.0.head(key)
        }
        fn get(&self, key: &ObjectKey) -> crate::sync::publish::ProviderResult<Vec<u8>> {
            self.0.get(key)
        }
        fn list_prefix(
            &self,
            prefix: &str,
        ) -> crate::sync::publish::ProviderResult<Vec<ObjectSummary>> {
            self.0.list_prefix(prefix)
        }
        fn delete(&mut self, key: &ObjectKey) -> crate::sync::publish::ProviderResult<bool> {
            self.0.delete(key)
        }
    }

    // Confirm and delete G6 so the underlying provider is clean, then test conservative default!
    provider.confirm_all_staged().unwrap();
    provider.delete(&g6_key).unwrap();
    provider.reset_metrics();
    let mut conservative = ConservativeProvider(&mut provider);
    let skip_default = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut conservative,
        chrono::Utc::now().timestamp_millis(),
    )
    .unwrap();
    assert!(matches!(skip_default, PruneOutcome::SkippedUnsafe { .. }));
    assert_eq!(provider.metrics().delete_requests, 0);

    // Clean prune on SimulatedProvider now succeeds cleanly!
    let _ = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert!(provider.head(&g1_key).unwrap().is_none());
}

// =============================================================================
// 22. Delta Finding 2: Same-number divergent self-confirmed G1 through reconcile
// =============================================================================

#[test]
fn same_number_divergent_self_confirmed_g1_reconciles_confirms_restarts_and_idles_cleanly() {
    let dest = test_dest("acct-d2", "lib-d2");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    // Replica A starts bound to `dest` and imports Book 1.
    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let writer_1 = load_local_state(&db_a).unwrap().writer_id;

    let src_1 = dir_a.path().join("orig_g1.epub");
    write_fixture_epub(&src_1, "Original G1 Book", "Author", "orig-g1-body", Some((10, 20, 30)));
    let book_1 = books::do_import_epub(src_1.to_str().unwrap(), &db_a).unwrap();

    // Clone Replica A BEFORE publishing G1 so the clone shares the exact same
    // `writer_1` and generation slot 1 (`G1`), then let BOTH publish divergent
    // G1 manifests to separate providers!
    checkpoint_and_drop(db_a);
    let clone_dir = TempDir::new().unwrap();
    copy_dir_recursive(dir_a.path(), clone_dir.path(), true);
    let db_a = Db::init(dir_a.path()).unwrap();
    let db_clone = Db::init(clone_dir.path()).unwrap();

    // Replica A confirms its own G1 (`D_self`) on `provider`.
    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);
    let g1_key = ObjectKey::manifest(dest.library_id.clone(), writer_1, 1).unwrap();
    let d_self = provider.head(&g1_key).unwrap().unwrap().digest;

    // Clone imports a competing Book 2 under the SAME `(writer_1, gen=1)` slot
    // on a separate `competing_provider`, producing a valid competing G1 (`D_competing`)!
    let mut competing_provider = SimulatedProvider::new();
    let src_2 = clone_dir.path().join("competing_g1.epub");
    write_fixture_epub(&src_2, "Competing G1 Book", "Author", "competing-g1-body", Some((90, 80, 70)));
    let book_2 = books::do_import_epub(src_2.to_str().unwrap(), &db_clone).unwrap();
    let book_2_bytes = fs::read(db_clone.resolve_path(&book_2.file_path)).unwrap();
    sync_and_confirm(
        &db_clone,
        &token_a,
        &mut competing_provider,
        ReconcileTrigger::Manual,
        &opts,
    );
    let d_competing = competing_provider.head(&g1_key).unwrap().unwrap().digest;
    assert_ne!(d_self, d_competing);

    // Build a provider whose `(writer_1, gen=1)` holds the competing G1
    // (same generation number 1 as A's self-confirmed receipt, divergent digest!).
    let mut forked_provider = competing_provider;
    // Also copy Book 1's blob onto forked_provider (or A already has it on disk).
    let book_1_bytes = fs::read(db_a.resolve_path(&book_1.file_path)).unwrap();
    let book_1_blob_key =
        ObjectKey::blob(dest.library_id.clone(), Sha256Digest::from_bytes(&book_1_bytes));
    let _ = forked_provider.inject_remote_object(book_1_blob_key, book_1_bytes.clone());

    // Make a pending local edit on Replica A BEFORE reconciling!
    books::do_update_reading_progress(&book_1.id, 55, Some("epubcfi(/6/55)"), &db_a).unwrap();
    let hl_local = bookmarks::do_add_highlight(
        &book_1.id,
        "epubcfi(/6/55!/2)",
        Some("green"),
        Some("Pending local edit during same-gen fork"),
        None,
        &db_a,
    )
    .unwrap();

    // Verify changed-GET safety:
    // (a) If GET 1 returns a different valid empty same-writer G1 than the
    //     listed competing digest, reconcile MUST fail closed without rotating
    //     or persisting a receipt for `D_competing`!
    let empty_g1_manifest = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":2,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        dest.library_id.as_str(),
        writer_1
    )
    .into_bytes();
    let competing_g1_bytes = forked_provider.get(&g1_key).unwrap();
    forked_provider.corrupt_next_get(g1_key.clone(), empty_g1_manifest.clone());
    let mismatch_err = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut forked_provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap_err();
    assert!(
        matches!(
            mismatch_err,
            ReconcileError::Format(
                FormatError::ByteLengthMismatch { .. } | FormatError::DigestMismatch { .. }
            ) | ReconcileError::Publish(DurablePublishError::Format(
                FormatError::ByteLengthMismatch { .. } | FormatError::DigestMismatch { .. }
            ))
        ),
        "changed manifest read must fail closed on length/digest mismatch: {mismatch_err:?}"
    );
    assert_eq!(load_local_state(&db_a).unwrap().writer_id, writer_1);
    assert!(load_writer_receive_states(&db_a, &dest).unwrap().is_empty());

    // (b) Queue `[competing_g1, competing_g1, empty_g1]` on `g1_key`: because
    //     direct-fork recovery reuses the EXACT verified manifest bytes from
    //     GET 1 for BOTH reconstruction and receipt persistence (zero unchecked
    //     repeat GETs!), the competing Book 2 MUST arrive intact (never
    //     silently replaced by the empty manifest on GET 3)!
    forked_provider.corrupt_next_get(g1_key.clone(), competing_g1_bytes.clone());
    forked_provider.corrupt_next_get(g1_key.clone(), competing_g1_bytes);
    forked_provider.corrupt_next_get(g1_key.clone(), empty_g1_manifest);
    forked_provider.reset_metrics();

    // Reconcile on Replica A: Step 2 rotates `writer_1 -> writer_2`, rescues
    // competing G1, projects BOTH books & edits, downloads Book 2, and Step 5
    // stages `writer_2 G1` WITHOUT failing on `DigestMismatch`!
    let rep_fork = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut forked_provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    let g1_get_count = forked_provider
        .metrics()
        .read_keys
        .iter()
        .filter(|(k, _)| k == &g1_key)
        .count();
    assert_eq!(
        g1_get_count, 1,
        "direct-fork recovery must reuse the verified manifest bytes from GET 1 with zero repeat GETs"
    );
    // Drain the 2 unused queued corrupt GETs so subsequent assertions read real provider state.
    let _ = forked_provider.get(&g1_key).unwrap();
    let _ = forked_provider.get(&g1_key).unwrap();
    let writer_2 = load_local_state(&db_a).unwrap().writer_id;
    assert_ne!(writer_2, writer_1);
    assert_eq!(rep_fork.receive.remote_check.rotated_from, Some(writer_1));
    assert_eq!(rep_fork.downloads.installed_books, 1);
    assert_eq!(
        books::query_book(&db_a, &book_2.id).unwrap().title,
        "Competing G1 Book",
        "competing Book 2 must never be silently lost to a changed repeat GET"
    );

    // Local self_confirmed provenance in `sync_writer_manifest_receipts` is preserved,
    // while `sync_writer_receive_state` tracks the rescued competing digest!
    let self_receipt_digest: String = db_a
        .reader()
        .query_row(
            "SELECT manifest_digest FROM sync_writer_manifest_receipts
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND writer_id = ?4 AND generation = 1 AND receipt_kind = 'self_confirmed'",
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                writer_1.to_string(),
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(self_receipt_digest, d_self.as_prefixed_str());
    let w1_recv = load_writer_receive_states(&db_a, &dest)
        .unwrap()
        .into_iter()
        .find(|w| w.writer_id == writer_1)
        .expect("rescued writer_1 must have independent receive state");
    assert_eq!(w1_recv.last_applied_generation, 1);
    assert_eq!(w1_recv.last_applied_manifest_digest, Some(d_competing));

    // Confirm staged `writer_2 G1` and verify clean confirmation (no repeat rotation!).
    forked_provider.confirm_all_staged().unwrap();
    let rep_confirm = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut forked_provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert!(rep_confirm.verified_complete);
    assert_eq!(load_local_state(&db_a).unwrap().writer_id, writer_2);

    // Restart Replica A (checkpoint, drop, reopen) and run an idle pass!
    checkpoint_and_drop(db_a);
    let db_a = Db::init(dir_a.path()).unwrap();
    forked_provider.reset_metrics();
    let rep_idle = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut forked_provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap();
    assert!(rep_idle.verified_complete);
    assert_eq!(load_local_state(&db_a).unwrap().writer_id, writer_2);
    assert_eq!(forked_provider.metrics().put_requests, 0);
    assert_eq!(forked_provider.metrics().get_requests, 0);
    assert!(matches!(rep_idle.publish, PublishCycleOutcome::UpToDate { .. }));

    // Verify BOTH edits & readable bytes survived intact!
    let b1_final = books::query_book(&db_a, &book_1.id).unwrap();
    let b2_final = books::query_book(&db_a, &book_2.id).unwrap();
    assert_eq!(b1_final.progress, 55);
    assert_eq!(b2_final.title, "Competing G1 Book");
    assert_eq!(fs::read(db_a.resolve_path(&b1_final.file_path)).unwrap(), book_1_bytes);
    assert_eq!(fs::read(db_a.resolve_path(&b2_final.file_path)).unwrap(), book_2_bytes);
    assert!(bookmarks::query_highlights(&db_a, &book_1.id)
        .unwrap()
        .iter()
        .any(|h| h.id == hl_local.id));

    // Tampering `(writer_1, 1)` to a THIRD digest STILL fails closed with DigestMismatch!
    let third_manifest = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":2,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        dest.library_id.as_str(),
        writer_1
    )
    .into_bytes();
    forked_provider.delete(&g1_key).unwrap();
    forked_provider
        .inject_remote_object(g1_key, third_manifest)
        .unwrap();
    let third_err = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut forked_provider,
        ReconcileTrigger::Periodic,
        &opts,
    )
    .unwrap_err();
    assert!(matches!(
        third_err,
        ReconcileError::Format(FormatError::DigestMismatch { .. })
    ));
}

// =============================================================================
// 23. Delta Finding 4: Tampered foreign-library download queue key rejected
//     before fetch or receipt
// =============================================================================

#[test]
fn tampered_foreign_library_download_queue_key_rejected_without_foreign_read_or_receipt() {
    let dest = test_dest("acct-d4", "lib-active-d4");
    let foreign_lib = LibraryId::parse("lib-foreign-d4").unwrap();
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let (dir_a, db_a, token_a) = init_bound_replica(&dest);
    let (_dir_b, db_b, token_b) = init_bound_replica(&dest);

    let src = dir_a.path().join("foreign_key_guard.epub");
    write_fixture_epub(&src, "Guarded Book", "Author", "guarded-body", Some((33, 44, 55)));
    let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
    let book_bytes = fs::read(db_a.resolve_path(&book.file_path)).unwrap();
    let book_digest = Sha256Digest::from_bytes(&book_bytes);

    // Inject identical bytes into `lib-foreign-d4` on the shared provider!
    let foreign_blob_key = ObjectKey::blob(foreign_lib, book_digest.clone());
    provider
        .inject_remote_object(foreign_blob_key.clone(), book_bytes)
        .unwrap();

    sync_and_confirm(&db_a, &token_a, &mut provider, ReconcileTrigger::Manual, &opts);

    // Interrupt B right after metadata merge & queueing, before downloads run.
    let mut interrupt_hook = |boundary: InstallBoundary, _target: Option<(&str, AssetKind)>| {
        if boundary == InstallBoundary::AfterMetadataMergeBeforeDownloads {
            Err("interrupt before downloads".to_string())
        } else {
            Ok(())
        }
    };
    let intr = reconcile_with_hooks(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
        Some(&mut interrupt_hook),
    )
    .unwrap_err();
    assert!(matches!(
        intr,
        ReconcileError::InterruptedAtBoundary {
            boundary: InstallBoundary::AfterMetadataMergeBeforeDownloads,
            ..
        }
    ));

    // Tamper with `sync_download_queue.object_key` to point to `lib-foreign-d4`!
    {
        let conn = db_b.conn.lock().unwrap();
        let updated = conn
            .execute(
                "UPDATE sync_download_queue
                 SET object_key = ?1
                 WHERE book_id = ?2 AND asset_kind = 'book_file'",
                params![foreign_blob_key.as_str(), book.id],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }

    // Resume with `verify_local_integrity = false`!
    provider.reset_metrics();
    let resume_opts = ReconcileOptions {
        verify_local_integrity: false,
        ..Default::default()
    };
    let err = reconcile(
        &db_b,
        &token_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &resume_opts,
    )
    .unwrap_err();
    assert!(
        matches!(err, ReconcileError::Format(FormatError::CrossLibraryObject { .. })),
        "foreign library blob key in download queue must fail closed: {err:?}"
    );
    assert!(
        !provider
            .metrics()
            .read_keys
            .iter()
            .any(|(k, _)| k == &foreign_blob_key),
        "must never read foreign-library blob key"
    );
    let known_blobs: i64 = db_b
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM sync_known_remote_blobs WHERE library_id = ?1",
            params![dest.library_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        known_blobs, 0,
        "must never record foreign-library blob as verified in active destination"
    );
}

// =============================================================================
// 24. Delta Finding: Restore prior-stage reconciliation rejects stale manifest
//     body without losing confirmed reviews, then clean retry credits once
// =============================================================================

#[test]
fn restore_prior_stage_reconcile_rejects_stale_manifest_get_preserving_reviews_and_stage() {
    let dest = test_dest("acct-restore-get", "lib-restore-get");
    let mut provider = SimulatedProvider::new();
    let opts = ReconcileOptions::default();

    let dir = TempDir::new().unwrap();
    let (book_id, vw_id, w1, g1_state) = {
        let db = Db::init(dir.path()).unwrap();
        capture_initial_library(&db).unwrap();
        let tok = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let src = dir.path().join("restore_rev.epub");
        write_fixture_epub(&src, "Restore Review Book", "Author", "restore-rev", None);
        let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
        let vw = vocab::do_add_vocab_word(&book.id, "salient", "notable", None, None, None, &db)
            .unwrap();
        // Review #1 -> confirm & observe W1/G1!
        vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
        sync_and_confirm(&db, &tok, &mut provider, ReconcileTrigger::Manual, &opts);
        let w1 = load_local_state(&db).unwrap().writer_id;
        let g1_state = load_replica_state(&db).unwrap();
        assert_eq!(g1_state.vocab_words[&vw.id].reviews.total(), 1);

        // Review #2 -> upload W1/G2, confirm remotely, close BEFORE observing!
        vocab::do_update_vocab_mastery(&vw.id, "mastered", None, &db).unwrap();
        let _ = reconcile(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            ReconcileTrigger::Manual,
            &opts,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        assert!(load_staged_generation_summary(&db, &dest).unwrap().is_some());
        checkpoint_and_drop(db);
        (book.id, vw.id, w1, g1_state)
    };

    // Simulate backup restore by removing `.sync-install-token` before reopen.
    fs::remove_file(install_token_path(dir.path())).unwrap();
    let db2 = Db::init(dir.path()).unwrap();
    let w2 = load_local_state(&db2).unwrap().writer_id;
    assert_ne!(w2, w1);
    let tok2 = bind_destination(
        &db2,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();

    // Omit G2 from listings only and inject a stale readable G2 manifest body
    // encoded from G1's state (1 review instead of 2) on the next GET of G2!
    let g2_key = ObjectKey::manifest(dest.library_id.clone(), w1, 2).unwrap();
    let stale_g2_bytes =
        crate::sync::format::encode_writer_generation(&dest.library_id, w1, 2, &g1_state)
            .unwrap()
            .manifest_bytes;
    provider.omit_from_list(g2_key.clone());
    provider.corrupt_next_get(g2_key.clone(), stale_g2_bytes);

    let err = reconcile(
        &db2,
        &tok2,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Launch,
        &opts,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            ReconcileError::Publish(DurablePublishError::Format(
                FormatError::ByteLengthMismatch { .. } | FormatError::DigestMismatch { .. }
            ))
        ),
        "stale manifest GET during prior-stage reconciliation must fail closed: {err:?}"
    );
    // Stage MUST remain pinned (not credited or abandoned!) and both reviews intact!
    let staged_still = load_staged_generation_summary(&db2, &dest)
        .unwrap()
        .expect("prior stage must remain pinned on stale GET failure");
    assert_eq!(staged_still.writer_id, w1);
    assert_eq!(staged_still.generation, 2);

    // Clean retry reads the real verified W1/G2, credits it ONCE, and preserves 2 exact reviews!
    let rep_retry = reconcile(
        &db2,
        &tok2,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &opts,
    )
    .unwrap();
    assert!(rep_retry.verified_complete);
    assert!(load_staged_generation_summary(&db2, &dest).unwrap().is_none());
    assert!(list_dirty_revisions(&db2).unwrap().is_empty());
    assert_eq!(load_replica_state(&db2).unwrap().vocab_words[&vw_id].reviews.total(), 2);
    assert_eq!(
        vocab::query_vocab_words(&db2, &book_id).unwrap()[0].review_count,
        2,
        "clean retry must credit W1/G2 exactly once and preserve both reviews"
    );
    provider.restore_to_list(&g2_key);
    let (remote_view, _) =
        crate::sync::publish::reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert_eq!(remote_view.vocab_words[&vw_id].reviews.total(), 2);
}
