//! Offline integration tests for durable SQLite publication (#370 M3b).
//!
//! Exercises real temporary SQLite databases, real M3a commands across desktop
//! and independent MCP read-write connections, real synthetic EPUB/PDF/cover
//! bytes, close/reopen restarts at every publication boundary, concurrent edits
//! and review deltas, abandoned unpublished imports, remote books awaiting
//! download, cloned/restored writer forks, disconnect/account-switch stale
//! callbacks, partial visibility, unsupported remote versions/modes, and
//! production runtime guards — all strictly offline against `SimulatedProvider`.

use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tempfile::TempDir;
use uuid::Uuid;

use crate::commands::{bookmarks, books, chats, collections, vocab};
use crate::db::Db;
use crate::sync::capture::{
    capture_initial_library, list_dirty_revisions, load_replica_state,
};
use crate::sync::format::{
    LibraryId, ObjectKey, ProtectionMode, Sha256Digest,
};
use crate::sync::identity::{
    install_token_path, load_local_state, rotate_writer_identity, CaptureState,
};
use crate::sync::merge::{SyncDomain, WriterId};
use crate::sync::publish::{
    abandon_paused_staged_generation, bind_destination, check_remote_compatibility_and_forks,
    deliver_confirmation_callback, disconnect_destination, handle_account_change,
    load_active_destination, load_destination, load_destination_writer,
    load_staged_generation_summary, merge_verified_remote_peer, observe_and_confirm_staged,
    publish_cycle, reconstruct_library_view, resume_destination_if_account_matches,
    stage_or_resume_local, upload_staged_to_provider, validate_protection_mode_for_runtime,
    AccountChangeOutcome, ConfirmOutcome, ConfirmationCallback, DestinationKey, DestinationStatus,
    DurablePublishError, PublishCycleOutcome, PublishError, PublicationRuntimeMode,
    SimulatedProvider, StageLocalOutcome, SyncObjectProvider, UploadOutcome,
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

/// Write a minimal valid EPUB with an optional embedded 1x1 PNG cover so
/// `do_import_epub` exercises real file hashing, cover extraction, and M3a capture.
fn write_fixture_epub(path: &Path, title: &str, author: &str, body_tag: &str, with_cover: bool) {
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
    let cover_manifest = if with_cover {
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
    let cover_png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let mut entries: Vec<(&str, &[u8])> = vec![
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container_xml),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes()),
        ("OEBPS/toc.ncx", ncx),
    ];
    if with_cover {
        entries.push(("OEBPS/cover.png", cover_png));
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

/// Write a minimal valid single-page PDF so `do_import_pdf` exercises real PDF
/// hashing and M3a capture without requiring external fixtures.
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

fn copy_dir_recursive(src: &Path, dst: &Path, include_install_token: bool) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !include_install_token && name_str == ".sync-install-token" {
            continue;
        }
        // Skip SQLite WAL/SHM transient files only after source DB is dropped & checkpointed.
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path, include_install_token);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

fn checkpoint_and_drop(db: Db) {
    {
        let conn = db.conn.lock().unwrap();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    drop(db);
}

#[test]
fn migration_016_upgrades_fresh_and_populated_v15_default_inactive_and_guards_pre_upgrade() {
    // 1. Fresh DB upgrades cleanly to current schema (>= v16), default-inactive, zero staging dir.
    let fresh_dir = TempDir::new().unwrap();
    let fresh_db = Db::init(fresh_dir.path()).unwrap();
    assert_eq!(fresh_db.schema_version(), 18);
    assert!(load_active_destination(&fresh_db).unwrap().is_none());
    assert!(!fresh_dir.path().join(".sync-staging").exists());

    // Local-only edits with sync off leave all migration-016 tables empty.
    let src_epub = fresh_dir.path().join("local.epub");
    write_fixture_epub(&src_epub, "Local Book", "Author", "local", true);
    let book = books::do_import_epub(src_epub.to_str().unwrap(), &fresh_db).unwrap();
    books::do_update_reading_progress(&book.id, 40, Some("epubcfi(/6/4)"), &fresh_db).unwrap();
    assert_eq!(load_local_state(&fresh_db).unwrap().capture_state, CaptureState::Inactive);
    assert!(load_active_destination(&fresh_db).unwrap().is_none());
    assert!(!fresh_dir.path().join(".sync-staging").exists());

    // 2. Populated v15 DB upgrades atomically to v16 preserving all v15 + legacy rows.
    let pop_dir = TempDir::new().unwrap();
    fs::create_dir_all(pop_dir.path().join("books")).unwrap();
    let pop_db_path = pop_dir.path().join("quill.db");
    let preserved_writer = WriterId::from_uuid(Uuid::new_v4());
    let preserved_token = Uuid::new_v4().hyphenated().to_string();
    {
        let conn = Connection::open(&pop_db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        Db::run_migrations_up_to(&conn, 15).unwrap();
        let ts = 1_700_000_000_000i64;
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
             VALUES ('b-v15', 'V15 Book', 'Author', 'books/b-v15.epub', 'epub', 'reading', 25, ?1, ?1)",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_local_state
               (id, writer_id, counter, revision_seq, install_token, capture_state, writer_generation, updated_at)
             VALUES (1, ?1, 7, 9, ?2, 'active', 2, ?3)",
            params![preserved_writer.to_string(), preserved_token, ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _pending_publish (id, ts, body_json, created_at)
             VALUES ('legacy-1', ?1, '{\"keep\":true}', ?1)",
            params![ts],
        )
        .unwrap();
        // Write matching install token file so Db::init keeps preserved_writer intact.
        fs::write(install_token_path(pop_dir.path()), format!("{preserved_token}\n")).unwrap();
    }

    // Before upgrading to v16, read-write open at v15 must fail closed on M3b calls.
    {
        let rw_v15 = Db::open_readwrite(&pop_db_path).unwrap();
        assert_eq!(rw_v15.schema_version(), 15);
        let dest = test_dest("acct-1", "lib-v15");
        let err = bind_destination(
            &rw_v15,
            dest,
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DurablePublishError::SchemaNotReady {
                actual: 15,
                expected: 16
            }
        ));
    }

    // Upgrade via Db::init to current schema (>= v16).
    let upgraded = Db::init(pop_dir.path()).unwrap();
    assert_eq!(upgraded.schema_version(), 18);
    let local_state = load_local_state(&upgraded).unwrap();
    assert_eq!(local_state.writer_id, preserved_writer);
    assert_eq!(local_state.counter, 7);
    assert_eq!(local_state.capture_state, CaptureState::Active);
    assert!(load_active_destination(&upgraded).unwrap().is_none());
    {
        let conn = upgraded.reader();
        let legacy_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM _pending_publish", [], |r| r.get(0))
            .unwrap();
        let dest_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_destinations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(legacy_cnt, 1);
        assert_eq!(dest_cnt, 0);
    }
}

#[test]
fn production_runtime_mode_rejects_unencrypted_test_draft_fail_closed() {
    assert_eq!(
        validate_protection_mode_for_runtime(
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::Production,
        ),
        Err(PublishError::DraftProtectionModeRejectedOutsideSimulator)
    );

    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();
    let dest = test_dest("acct-prod", "lib-prod");

    let err = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::Production,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        DurablePublishError::Publish(PublishError::DraftProtectionModeRejectedOutsideSimulator)
    ));
    assert!(load_destination(&db, &dest).unwrap().is_none());

    // Even if bound in simulator mode, production mode rejects every publication entry point.
    let token = bind_destination(
        &db,
        dest,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();
    assert!(matches!(
        check_remote_compatibility_and_forks(
            &db,
            &token,
            PublicationRuntimeMode::Production,
            &provider
        ),
        Err(DurablePublishError::Publish(
            PublishError::DraftProtectionModeRejectedOutsideSimulator
        ))
    ));
    assert!(matches!(
        stage_or_resume_local(&db, &token, PublicationRuntimeMode::Production, &provider),
        Err(DurablePublishError::Publish(
            PublishError::DraftProtectionModeRejectedOutsideSimulator
        ))
    ));
    assert!(matches!(
        publish_cycle(&db, &token, PublicationRuntimeMode::Production, &mut provider),
        Err(DurablePublishError::Publish(
            PublishError::DraftProtectionModeRejectedOutsideSimulator
        ))
    ));
}

#[test]
fn full_9_domain_publication_and_page_turn_zero_blob_reads_and_idle_noop() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    // Populate real EPUB (with cover), real PDF, highlights, bookmarks, vocab,
    // collections, memberships, chats, and chat messages.
    let epub_src = dir.path().join("src_a.epub");
    let pdf_src = dir.path().join("src_b.pdf");
    write_fixture_epub(&epub_src, "Dune", "Frank Herbert", "arrakis-body", true);
    write_fixture_pdf(&pdf_src, "Paper PDF");

    let epub = books::do_import_epub(epub_src.to_str().unwrap(), &db).unwrap();
    let pdf = books::do_import_pdf(pdf_src.to_str().unwrap(), &db).unwrap();

    books::do_update_reading_progress(&epub.id, 15, Some("epubcfi(/6/4!/2/2)"), &db).unwrap();
    books::do_update_reading_progress(
        &pdf.id,
        50,
        Some("pdf:v1:p1;r0,0,10,10"),
        &db,
    )
    .unwrap();
    let _hl = bookmarks::do_add_highlight(
        &epub.id,
        "epubcfi(/6/4!/2/4)",
        Some("yellow"),
        Some("Fear is the mind-killer"),
        Some("Quote"),
        &db,
    )
    .unwrap();
    let _bm = bookmarks::do_add_bookmark(&pdf.id, "pdf:v1:p1;r1,1,5,5", Some("Page 1"), &db)
        .unwrap();
    let vw = vocab::do_add_vocab_word(
        &epub.id,
        "gom jabbar",
        "test",
        Some("context"),
        None,
        Some("epubcfi(/6/4)"),
        &db,
    )
    .unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_005_000_000), &db).unwrap();
    let col = collections::do_create_collection("Sci-Fi", &db).unwrap();
    collections::do_add_book_to_collection(&col.id, &epub.id, &db).unwrap();
    let chat = chats::do_create_chat(&epub.id, Some("Dune Chat"), Some("gpt"), &db).unwrap();
    chats::do_save_chat_message(&chat.id, "user", "Explain spice", None, None, &db).unwrap();
    chats::do_save_chat_message(&chat.id, "assistant", "Melange", None, None, &db).unwrap();

    let dest = test_dest("acct-1", "lib-full");
    let token = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    let expected_blob_count = {
        let state = load_replica_state(&db).unwrap();
        let unique: std::collections::BTreeSet<String> = state
            .project()
            .content_refs
            .into_iter()
            .map(|r| r.digest)
            .collect();
        // EPUB + EPUB cover + PDF (+ PDF cover when PDFium renders page 1)
        assert!(unique.len() >= 3);
        unique.len()
    };

    // Gen 1 stages dependencies + manifest, awaits remote confirmation.
    let cyc1 = publish_cycle(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    let (writer_id, gen1_manifest_key) = match cyc1 {
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation,
            manifest_key,
            pinned_blob_reads,
            ..
        } => {
            assert_eq!(generation, 1);
            assert_eq!(pinned_blob_reads, expected_blob_count);
            (writer_id, manifest_key)
        }
        other => panic!("expected StagedPendingConfirmation, got {other:?}"),
    };
    // Manifest must be staged LAST after blobs and chunks.
    let staged_keys = provider.newly_staged_keys();
    assert_eq!(staged_keys.last(), Some(&gen1_manifest_key));
    assert!(!list_dirty_revisions(&db).unwrap().is_empty());

    // Confirm all objects remotely and complete Gen 1.
    provider.confirm_all_staged().unwrap();
    let cyc1_confirm = publish_cycle(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(matches!(
        cyc1_confirm,
        PublishCycleOutcome::Confirmed {
            generation: 1,
            retained_newer_revisions: 0,
            ..
        }
    ));
    assert!(list_dirty_revisions(&db).unwrap().is_empty());
    assert!(load_staged_generation_summary(&db, &dest).unwrap().is_none());

    // Staging blob directory should have zero leftover files after confirmation.
    let leftover_pins: Vec<_> = fs::read_dir(dir.path().join(".sync-staging/blobs"))
        .unwrap()
        .collect();
    assert!(leftover_pins.is_empty());

    // Reconstruct full library view from provider and compare against SQLite state.
    let (reconstructed_1, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert_eq!(reconstructed_1, load_replica_state(&db).unwrap());

    // Now perform ONLY a page turn on the EPUB.
    provider.clear_ops();
    books::do_update_reading_progress(&epub.id, 42, Some("epubcfi(/6/8!/4/2)"), &db).unwrap();

    // Even if we inspect staged objects & pinned_blob_reads, a page turn MUST
    // touch ZERO book/cover blobs, ZERO catalog/annotations/chat chunks!
    let stage2 = stage_or_resume_local(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap();
    match stage2 {
        StageLocalOutcome::StagedNew {
            summary,
            pinned_blob_reads,
            abandoned_invalidated_generation,
        } => {
            assert_eq!(summary.writer_id, writer_id);
            assert_eq!(summary.generation, 2);
            assert_eq!(summary.staged_blobs, 0);
            assert_eq!(summary.staged_chunks, 1, "only reading_state chunk changes");
            assert_eq!(summary.reused_blobs, expected_blob_count);
            assert_eq!(summary.reused_chunks, 3, "catalog, annotations, chat reused");
            assert_eq!(pinned_blob_reads, 0);
            assert_eq!(abandoned_invalidated_generation, None);
        }
        other => panic!("expected StagedNew for Gen 2, got {other:?}"),
    }

    upload_staged_to_provider(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    let gen2_uploads = provider.newly_staged_keys();
    assert_eq!(gen2_uploads.len(), 2, "only reading_state chunk + manifest");
    assert!(gen2_uploads
        .iter()
        .all(|k| !matches!(k, ObjectKey::Blob { .. })));

    provider.confirm_all_staged().unwrap();
    let conf2 = observe_and_confirm_staged(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    assert!(matches!(conf2, ConfirmOutcome::Confirmed { generation: 2, .. }));

    // Repeated idle publish cycle must be an exact no-op with zero provider writes.
    provider.clear_ops();
    let idle = publish_cycle(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(matches!(idle, PublishCycleOutcome::UpToDate { .. }));
    assert!(provider.newly_staged_keys().is_empty());
}

#[test]
fn crash_and_restart_at_every_stage_resumes_exact_pinned_bytes_and_reordered_confirmations() {
    let dir = TempDir::new().unwrap();
    let dest = test_dest("acct-restart", "lib-restart");
    let mut provider = SimulatedProvider::new();

    // Step 1: Import book, bind, stage locally, then CRASH (drop Db) before any upload.
    let (writer_id, pinned_manifest_key, pinned_manifest_digest, blob_keys, chunk_keys) = {
        let db = Db::init(dir.path()).unwrap();
        capture_initial_library(&db).unwrap();
        let src = dir.path().join("crash.epub");
        write_fixture_epub(&src, "Restart Book", "Author", "restart-body", true);
        let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
        bookmarks::do_add_highlight(
            &book.id,
            "epubcfi(/6/2)",
            Some("blue"),
            Some("Note before crash"),
            None,
            &db,
        )
        .unwrap();

        let token = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let StageLocalOutcome::StagedNew { summary, .. } = stage_or_resume_local(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap()
        else {
            panic!("expected StagedNew");
        };

        // Read planned blob and chunk keys for deterministic failure/confirm injection.
        let conn = db.reader();
        let mut stmt = conn
            .prepare("SELECT object_key, object_kind FROM sync_staged_objects ORDER BY object_key")
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let blobs: Vec<ObjectKey> = rows
            .iter()
            .filter(|(_, k)| k == "blob")
            .map(|(s, _)| ObjectKey::parse(s).unwrap())
            .collect();
        let chunks: Vec<ObjectKey> = rows
            .iter()
            .filter(|(_, k)| k == "chunk")
            .map(|(s, _)| ObjectKey::parse(s).unwrap())
            .collect();
        drop(stmt);
        drop(conn);
        checkpoint_and_drop(db);
        (
            summary.writer_id,
            summary.manifest_key,
            summary.manifest_digest,
            blobs,
            chunks,
        )
    };
    assert_eq!(blob_keys.len(), 2);
    assert!(!chunk_keys.is_empty());

    // Step 2: Restart after local staging. Fail one blob transiently, verify
    // manifest is held back, then CRASH again before retry.
    provider.fail_next_put(blob_keys[1].clone(), "simulated network blip");
    {
        let db = Db::init(dir.path()).unwrap();
        let token = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        assert_eq!(token.binding_epoch, 1, "restart preserves active epoch");

        let resumed = stage_or_resume_local(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap();
        match resumed {
            StageLocalOutcome::ResumedExisting(s) => {
                assert_eq!(s.writer_id, writer_id);
                assert_eq!(s.generation, 1);
                assert_eq!(s.manifest_key, pinned_manifest_key);
                assert_eq!(s.manifest_digest, pinned_manifest_digest);
            }
            other => panic!("expected ResumedExisting, got {other:?}"),
        }

        let up = upload_staged_to_provider(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        assert!(matches!(
            up,
            UploadOutcome::NeedsRetry {
                failed_objects: 1,
                remaining_unstaged: 1,
                ..
            }
        ));
        assert_eq!(
            provider.confirmation_status(&pinned_manifest_key).unwrap(),
            crate::sync::publish::ConfirmationStatus::Missing
        );
        checkpoint_and_drop(db);
    }

    // Step 3: Restart after partial upload, retry upload (stages failed blob +
    // manifest using the EXACT pinned bytes), confirm MANIFEST FIRST (reordered!)
    // and verify dirty revisions are NOT cleared yet, then CRASH again!
    {
        let db = Db::init(dir.path()).unwrap();
        let token = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let up = upload_staged_to_provider(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        assert!(matches!(
            up,
            UploadOutcome::StagedAllDependenciesAndManifest { generation: 1, .. }
        ));

        // Confirm manifest BEFORE blobs & chunks (reordered confirmation) + repeat it.
        provider.confirm_key(&pinned_manifest_key).unwrap();
        provider.confirm_key(&pinned_manifest_key).unwrap();
        let obs = observe_and_confirm_staged(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        assert!(matches!(
            obs,
            ConfirmOutcome::PendingConfirmation {
                generation: 1,
                confirmed_objects: 1,
                ..
            }
        ));
        assert!(!list_dirty_revisions(&db).unwrap().is_empty());
        assert!(load_staged_generation_summary(&db, &dest).unwrap().is_some());
        checkpoint_and_drop(db);
    }

    // Step 4: Confirm remaining chunks and blobs, then restart and observe final confirmation.
    for key in chunk_keys.iter().chain(blob_keys.iter()) {
        provider.confirm_key(key).unwrap();
    }
    {
        let db = Db::init(dir.path()).unwrap();
        let token = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let conf = observe_and_confirm_staged(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        match conf {
            ConfirmOutcome::Confirmed {
                generation: 1,
                manifest_digest,
                ..
            } => {
                assert_eq!(manifest_digest, pinned_manifest_digest);
            }
            other => panic!("expected Confirmed, got {other:?}"),
        }
        assert!(list_dirty_revisions(&db).unwrap().is_empty());
        assert!(load_staged_generation_summary(&db, &dest).unwrap().is_none());
        let writer_rec = load_destination_writer(&db, &dest, writer_id)
            .unwrap()
            .unwrap();
        assert_eq!(writer_rec.last_allocated_generation, 1);
        assert_eq!(writer_rec.last_confirmed_generation, 1);
        assert_eq!(
            writer_rec.last_confirmed_manifest_digest,
            Some(pinned_manifest_digest)
        );
    }
}

#[test]
fn concurrent_desktop_and_mcp_edits_preserve_newer_edits_review_deltas_and_causal_bases() {
    let dir = TempDir::new().unwrap();
    let db_desktop = Db::init(dir.path()).unwrap();
    capture_initial_library(&db_desktop).unwrap();
    let db_mcp = Db::open_readwrite(&dir.path().join("quill.db")).unwrap();

    let epub_src = dir.path().join("concurrent.epub");
    write_fixture_epub(&epub_src, "Original Title", "Author", "conc-body", false);
    let book = books::do_import_epub(epub_src.to_str().unwrap(), &db_desktop).unwrap();
    books::do_update_reading_progress(&book.id, 20, Some("epubcfi(/6/4)"), &db_desktop).unwrap();
    let vw = vocab::do_add_vocab_word(
        &book.id,
        "ephemeral",
        "short-lived",
        None,
        None,
        None,
        &db_desktop,
    )
    .unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db_desktop).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db_desktop).unwrap();

    let dest = test_dest("acct-conc", "lib-conc");
    let token = bind_destination(
        &db_desktop,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Stage & upload Gen 1 (contains Original Title, 20%, 2 reviews) — NOT confirmed yet!
    let cyc1 = publish_cycle(
        &db_desktop,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(matches!(
        cyc1,
        PublishCycleOutcome::StagedPendingConfirmation { generation: 1, .. }
    ));

    // Concurrent edits from BOTH desktop and independent MCP connection while Gen 1 is in flight!
    books::do_update_book(&book.id, Some("Title v2"), None, None, None, &db_desktop).unwrap();
    books::do_update_book(&book.id, Some("Title v3"), None, None, None, &db_desktop).unwrap();
    books::do_update_reading_progress(&book.id, 65, Some("epubcfi(/6/12)"), &db_desktop).unwrap();

    // Standalone MCP connection reviews the SAME vocab word 2 more times & adds a highlight!
    vocab::do_update_vocab_mastery(&vw.id, "mastered", Some(1_800_000_000_000), &db_mcp).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "mastered", Some(1_800_100_000_000), &db_mcp).unwrap();
    let mcp_hl = bookmarks::do_add_highlight(
        &book.id,
        "epubcfi(/6/12!/2)",
        Some("green"),
        Some("MCP highlight"),
        None,
        &db_mcp,
    )
    .unwrap();

    // Confirm Gen 1 remotely and run exact acknowledgment.
    provider.confirm_all_staged().unwrap();
    let conf1 = observe_and_confirm_staged(
        &db_desktop,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    match conf1 {
        ConfirmOutcome::Confirmed {
            generation: 1,
            cleared_revisions,
            retained_newer_revisions,
            ..
        } => {
            assert!(cleared_revisions >= 4, "unchanged book/vocab fields cleared");
            assert_eq!(
                retained_newer_revisions, 4,
                "title, position, vocab.schedule, vocab.reviews retained"
            );
        }
        other => panic!("expected Confirmed, got {other:?}"),
    }

    // Verify exact remaining dirty revisions and exact subtracted review delta (4 - 2 = 2).
    let remaining_dirty = list_dirty_revisions(&db_desktop).unwrap();
    let review_dirty = remaining_dirty
        .iter()
        .find(|d| d.domain == SyncDomain::VocabWords && d.field == "reviews")
        .expect("newer MCP reviews must remain dirty");
    assert_eq!(review_dirty.unpublished_review_delta, 2);

    let title_dirty = remaining_dirty
        .iter()
        .find(|d| d.domain == SyncDomain::Books && d.field == "title")
        .expect("newer title must remain dirty");
    let w1 = load_local_state(&db_desktop).unwrap().writer_id;
    assert!(
        title_dirty.base_supersedes.get(&w1) > 0,
        "confirming Gen 1 must advance base_supersedes on newer concurrent title edit"
    );

    assert!(
        remaining_dirty
            .iter()
            .any(|d| d.domain == SyncDomain::Highlights && d.entity_id == mcp_hl.id),
        "brand-new concurrent MCP highlight must remain dirty"
    );

    // Now simulate a writer rotation (fork/restore) right after Gen 1 confirmed,
    // BEFORE Gen 2 publishes! Confirm ZERO false conflicts and ZERO review double-counting!
    let rotated = rotate_writer_identity(&db_desktop).unwrap();
    assert_ne!(rotated.writer_id, w1);

    let cyc2 = publish_cycle(
        &db_desktop,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(matches!(
        cyc2,
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation: 1,
            ..
        } if writer_id == rotated.writer_id
    ));
    provider.confirm_all_staged().unwrap();
    let conf2 = observe_and_confirm_staged(
        &db_desktop,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    assert!(matches!(conf2, ConfirmOutcome::Confirmed { generation: 1, .. }));
    assert!(list_dirty_revisions(&db_desktop).unwrap().is_empty());

    // Reconstruct full library across W1 Gen 1 + W2 Gen 1.
    let (merged, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    let book_rec = merged.books.get(&book.id).unwrap();
    assert_eq!(
        book_rec.title.grouped_values().len(),
        1,
        "updated base_supersedes prevents false title conflict across writer rotation"
    );
    assert_eq!(book_rec.title.grouped_values()[0].value, "Title v3");

    let rs_rec = merged.reading_states.get(&book.id).unwrap();
    assert_eq!(
        rs_rec.position.grouped_values().len(),
        1,
        "updated base_supersedes prevents false reading_state conflict across writer rotation"
    );
    assert_eq!(rs_rec.position.grouped_values()[0].value.progress, 65);

    let vw_rec = merged.vocab_words.get(&vw.id).unwrap();
    assert_eq!(
        vw_rec.reviews.total(),
        4,
        "2 published on W1 + 2 reissued on W2 = 4 (zero double-counting)"
    );
    assert_eq!(vw_rec.reviews.writer_increments.get(&w1), Some(&2));
    assert_eq!(
        vw_rec.reviews.writer_increments.get(&rotated.writer_id),
        Some(&2)
    );
    assert!(merged.highlights.contains_key(&mcp_hl.id));
}

#[test]
fn deleted_unpublished_import_abandons_staged_gen_without_reusing_generation_or_stalling() {
    let dir = TempDir::new().unwrap();
    let dest = test_dest("acct-abandon", "lib-abandon");
    let mut provider = SimulatedProvider::new();

    let (book_a_id, book_b_id, writer_id) = {
        let db = Db::init(dir.path()).unwrap();
        capture_initial_library(&db).unwrap();

        let src_b = dir.path().join("keep_b.epub");
        write_fixture_epub(&src_b, "Keep Book", "Author", "keep-b", false);
        let book_b = books::do_import_epub(src_b.to_str().unwrap(), &db).unwrap();

        let token = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        // Publish & confirm Gen 1 with Book B.
        publish_cycle(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();

        // Import Book A (unpublished!) and stage Gen 2 locally, then fail Book A's blob upload.
        let src_a = dir.path().join("ephemeral_a.epub");
        write_fixture_epub(&src_a, "Deleted Before Upload", "Author", "ephemeral-a", true);
        let book_a = books::do_import_epub(src_a.to_str().unwrap(), &db).unwrap();

        let StageLocalOutcome::StagedNew { summary, .. } = stage_or_resume_local(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap()
        else {
            panic!("expected Gen 2 staged");
        };
        assert_eq!(summary.generation, 2);
        assert_eq!(summary.staged_blobs, 2);

        let a_digest = {
            let state = load_replica_state(&db).unwrap();
            Sha256Digest::parse_canonical(&state.books[&book_a.id].file_ref.digest).unwrap()
        };
        let a_blob_key = ObjectKey::blob(dest.library_id.clone(), a_digest);
        provider.fail_next_put(a_blob_key, "offline before upload");
        let up = upload_staged_to_provider(
            &db,
            &token,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        assert!(matches!(up, UploadOutcome::NeedsRetry { generation: 2, .. }));

        // User deletes unpublished Book A (removing its local EPUB file) and edits Book B.
        books::do_delete_book(&book_a.id, &db).unwrap();
        assert!(!db.resolve_path(&book_a.file_path).exists());
        books::do_update_reading_progress(&book_b.id, 77, Some("epubcfi(/6/14)"), &db).unwrap();

        let w = load_local_state(&db).unwrap().writer_id;
        checkpoint_and_drop(db);
        (book_a.id, book_b.id, w)
    };

    // Restart and publish: Gen 2 must be abandoned (never reused!), Gen 3 publishes deletion!
    let db = Db::init(dir.path()).unwrap();
    let token = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let cyc = publish_cycle(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    match cyc {
        PublishCycleOutcome::StagedPendingConfirmation {
            generation,
            abandoned_generations,
            pinned_blob_reads,
            ..
        } => {
            assert_eq!(abandoned_generations, vec![2]);
            assert_eq!(generation, 3, "abandoned generation 2 must never be reused");
            assert_eq!(pinned_blob_reads, 0, "must not read deleted book or unchanged Book B");
        }
        other => panic!("expected StagedPendingConfirmation for Gen 3, got {other:?}"),
    }

    provider.confirm_all_staged().unwrap();
    let conf = observe_and_confirm_staged(
        &db,
        &token,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    assert!(matches!(conf, ConfirmOutcome::Confirmed { generation: 3, .. }));
    assert!(list_dirty_revisions(&db).unwrap().is_empty());

    // Gen 2 manifest MUST NOT exist remotely; Gen 3 manifest MUST exist.
    let gen2_key = ObjectKey::manifest(dest.library_id.clone(), writer_id, 2).unwrap();
    let gen3_key = ObjectKey::manifest(dest.library_id.clone(), writer_id, 3).unwrap();
    assert!(provider.head(&gen2_key).unwrap().is_none());
    assert!(provider.head(&gen3_key).unwrap().is_some());

    // Reconstructed state preserves deleted Book A history while omitting its blob.
    let (merged, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert!(merged.books.contains_key(&book_a_id));
    let proj = merged.project();
    assert!(!proj.books.contains_key(&book_a_id));
    assert!(proj.books.contains_key(&book_b_id));
    assert_eq!(proj.reading_states[&book_b_id].projected.as_ref().unwrap().progress, 77);
}

#[test]
fn published_remote_book_awaiting_local_download_never_blocks_unrelated_local_edit() {
    let dir_local = TempDir::new().unwrap();
    let dir_peer = TempDir::new().unwrap();
    let db_local = Db::init(dir_local.path()).unwrap();
    let db_peer = Db::init(dir_peer.path()).unwrap();
    capture_initial_library(&db_local).unwrap();
    capture_initial_library(&db_peer).unwrap();

    let dest = test_dest("acct-shared", "lib-shared");
    let tok_local = bind_destination(
        &db_local,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let tok_peer = bind_destination(
        &db_peer,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Local imports Book A and confirms Gen 1.
    let src_a = dir_local.path().join("book_a.epub");
    write_fixture_epub(&src_a, "Local Book A", "Author A", "body-a", true);
    let book_a = books::do_import_epub(src_a.to_str().unwrap(), &db_local).unwrap();
    publish_cycle(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // Peer imports Book B (distinct bytes never downloaded to dir_local!) and confirms Gen 1.
    let src_b = dir_peer.path().join("book_b.epub");
    write_fixture_epub(&src_b, "Remote Book B", "Author B", "body-b-remote-only", true);
    let book_b = books::do_import_epub(src_b.to_str().unwrap(), &db_peer).unwrap();
    let peer_writer = load_local_state(&db_peer).unwrap().writer_id;
    publish_cycle(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // Local merges Peer's verified metadata (Book B now alive in sync_books, NO local file!).
    let merged_gen = merge_verified_remote_peer(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        peer_writer,
    )
    .unwrap();
    assert_eq!(merged_gen, Some(1));
    assert!(load_replica_state(&db_local).unwrap().books.contains_key(&book_b.id));

    // Local makes an unrelated edit on Book A and publishes Gen 2 without downloading Book B.
    provider.clear_ops();
    books::do_update_reading_progress(&book_a.id, 88, Some("epubcfi(/6/16)"), &db_local).unwrap();
    let cyc = publish_cycle(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    match cyc {
        PublishCycleOutcome::StagedPendingConfirmation {
            generation: 2,
            pinned_blob_reads: 0,
            ..
        } => {}
        other => panic!("expected Gen 2 with 0 blob reads, got {other:?}"),
    }
    provider.confirm_all_staged().unwrap();
    let conf = observe_and_confirm_staged(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    assert!(matches!(conf, ConfirmOutcome::Confirmed { generation: 2, .. }));

    let (final_view, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    let proj = final_view.project();
    assert!(proj.books.contains_key(&book_a.id));
    assert!(proj.books.contains_key(&book_b.id));
    assert_eq!(proj.reading_states[&book_a.id].projected.as_ref().unwrap().progress, 88);
}

#[test]
fn cloned_writers_unexplained_advance_and_competing_staged_gen_recover_without_overwriting() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let dir_c = TempDir::new().unwrap();
    let dest = test_dest("acct-fork", "lib-fork");
    let mut provider = SimulatedProvider::new();

    // Seed original DB A and confirm W1 Gen 1.
    let (w1, book_id, hl_id, vw_id) = {
        let db_a = Db::init(dir_a.path()).unwrap();
        capture_initial_library(&db_a).unwrap();
        let src = dir_a.path().join("fork.epub");
        write_fixture_epub(&src, "Fork Book", "Author", "fork-body", false);
        let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
        let hl = bookmarks::do_add_highlight(
            &book.id,
            "epubcfi(/6/4)",
            Some("yellow"),
            Some("Base note"),
            Some("Quote"),
            &db_a,
        )
        .unwrap();
        let vw = vocab::do_add_vocab_word(&book.id, "schism", "split", None, None, None, &db_a)
            .unwrap();
        vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db_a).unwrap();

        let tok = bind_destination(
            &db_a,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(
            &db_a,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(
            &db_a,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        let w1 = load_local_state(&db_a).unwrap().writer_id;
        checkpoint_and_drop(db_a);
        (w1, book.id, hl.id, vw.id)
    };

    // Clone A INCLUDING `.sync-install-token` into B and C (identical writer_id W1!).
    copy_dir_recursive(dir_a.path(), dir_b.path(), true);
    copy_dir_recursive(dir_a.path(), dir_c.path(), true);

    let db_a = Db::init(dir_a.path()).unwrap();
    let db_b = Db::init(dir_b.path()).unwrap();
    let db_c = Db::init(dir_c.path()).unwrap();
    assert_eq!(load_local_state(&db_a).unwrap().writer_id, w1);
    assert_eq!(load_local_state(&db_b).unwrap().writer_id, w1);
    assert_eq!(load_local_state(&db_c).unwrap().writer_id, w1);

    let tok_a = bind_destination(
        &db_a,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let tok_b = bind_destination(
        &db_b,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let tok_c = bind_destination(
        &db_c,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();

    // Clone C stages competing W1 Gen 2 LOCALLY BEFORE Clone A publishes!
    let bm_c = bookmarks::do_add_bookmark(&book_id, "epubcfi(/6/20)", Some("Clone C"), &db_c)
        .unwrap();
    let StageLocalOutcome::StagedNew {
        summary: c_staged, ..
    } = stage_or_resume_local(
        &db_c,
        &tok_c,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap()
    else {
        panic!("expected Clone C to stage W1 Gen 2 locally");
    };
    assert_eq!(c_staged.generation, 2);

    // Clone A makes edits and publishes + confirms W1 Gen 2 first!
    bookmarks::do_update_highlight_note(&hl_id, "Clone A note", &db_a).unwrap();
    vocab::do_update_vocab_mastery(&vw_id, "learning", None, &db_a).unwrap();
    let bm_a = bookmarks::do_add_bookmark(&book_id, "epubcfi(/6/10)", Some("Clone A"), &db_a)
        .unwrap();
    publish_cycle(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    let w1_gen2_key = ObjectKey::manifest(dest.library_id.clone(), w1, 2).unwrap();
    let w1_gen2_bytes_before = provider.get(&w1_gen2_key).unwrap();

    // Scenario A: Clone B makes divergent edits and runs publish_cycle -> detects
    // unexplained W1 Gen 2 BEFORE publishing, rotates W1 -> W2, merges W1 Gen 2,
    // and publishes W2 Gen 1!
    bookmarks::do_update_highlight_note(&hl_id, "Clone B note", &db_b).unwrap();
    vocab::do_update_vocab_mastery(&vw_id, "mastered", None, &db_b).unwrap();
    let bm_b = bookmarks::do_add_bookmark(&book_id, "epubcfi(/6/14)", Some("Clone B"), &db_b)
        .unwrap();

    let cyc_b = publish_cycle(
        &db_b,
        &tok_b,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    let w2 = match cyc_b {
        PublishCycleOutcome::StagedPendingConfirmation {
            remote_check,
            writer_id,
            generation: 1,
            ..
        } => {
            assert_eq!(remote_check.rotated_from, Some(w1));
            assert!(remote_check.fork_reason.is_some());
            assert_eq!(remote_check.merged_remote_generations, vec![(w1, 2)]);
            assert_ne!(writer_id, w1);
            writer_id
        }
        other => panic!("expected fork rotation and W2 Gen 1 staging, got {other:?}"),
    };
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_b,
        &tok_b,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // Scenario B: Clone C ALREADY had competing W1 Gen 2 staged locally AND we
    // hide W1 Gen 2 from list_prefix/get: Clone C detects the conflict via
    // confirmation_status / OccupiedKeyConflict, fails closed with
    // CompetingGenerationUnavailable while W1 Gen 2 is hidden (never overwriting
    // W1 Gen 2 or dropping divergent history), and recovers cleanly once revealed!
    provider.hide_key(w1_gen2_key.clone());
    let hidden_err = publish_cycle(
        &db_c,
        &tok_c,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap_err();
    assert!(matches!(
        hidden_err,
        DurablePublishError::CompetingGenerationUnavailable { .. }
    ));

    provider.reveal_key(&w1_gen2_key);
    let cyc_c = publish_cycle(
        &db_c,
        &tok_c,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    let w3 = match cyc_c {
        PublishCycleOutcome::StagedPendingConfirmation {
            remote_check,
            writer_id,
            generation: 1,
            ..
        } => {
            assert_eq!(remote_check.rotated_from, Some(w1));
            assert_ne!(writer_id, w1);
            assert_ne!(writer_id, w2);
            writer_id
        }
        other => panic!("expected Clone C conflict rotation to W3 Gen 1, got {other:?}"),
    };
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_c,
        &tok_c,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // W1 Gen 2 on provider MUST NEVER have been overwritten!
    assert_eq!(provider.get(&w1_gen2_key).unwrap(), w1_gen2_bytes_before);
    // Clone C kept W1's last_allocated_generation == 2 intact even after abandoning.
    assert_eq!(
        load_destination_writer(&db_c, &dest, w1)
            .unwrap()
            .unwrap()
            .last_allocated_generation,
        2
    );

    // Full merged library across W1 Gen 2 + W2 Gen 1 + W3 Gen 1 preserves ALL edits!
    let (merged, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    let hl_notes: Vec<Option<String>> = merged.highlights[&hl_id]
        .note
        .grouped_values()
        .into_iter()
        .map(|g| g.value)
        .collect();
    assert!(hl_notes.contains(&Some("Clone A note".to_string())));
    assert!(hl_notes.contains(&Some("Clone B note".to_string())));
    assert!(!hl_notes.contains(&Some("Base note".to_string())));

    assert!(merged.bookmarks.contains_key(&bm_a.id));
    assert!(merged.bookmarks.contains_key(&bm_b.id));
    assert!(merged.bookmarks.contains_key(&bm_c.id));
    assert_eq!(
        merged.vocab_words[&vw_id].reviews.total(),
        3,
        "1 base + 1 Clone A + 1 Clone B = 3 total reviews"
    );
    assert_ne!(w2, w3);
}

#[test]
fn restored_backup_without_install_token_rotates_reconciles_prior_writer_and_preserves_both() {
    let dir_live = TempDir::new().unwrap();
    let dir_backup = TempDir::new().unwrap();
    let dest = test_dest("acct-restore", "lib-restore");
    let mut provider = SimulatedProvider::new();

    // 1. Live DB confirms W1 Gen 1.
    let (w1, book_id) = {
        let db = Db::init(dir_live.path()).unwrap();
        capture_initial_library(&db).unwrap();
        let src = dir_live.path().join("restore.epub");
        write_fixture_epub(&src, "Title Gen1", "Author", "restore-body", false);
        let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
        let tok = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        let w1 = load_local_state(&db).unwrap().writer_id;
        checkpoint_and_drop(db);
        (w1, book.id)
    };

    // 2. Take backup WITHOUT `.sync-install-token` (simulating Time Machine exclusion).
    copy_dir_recursive(dir_live.path(), dir_backup.path(), false);

    // 3. Live DB advances to W1 Gen 2 (edits title + adds highlight).
    let remote_hl_id = {
        let db = Db::init(dir_live.path()).unwrap();
        let tok = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        books::do_update_book(&book_id, Some("Title Gen2 Remote"), None, None, None, &db).unwrap();
        let hl = bookmarks::do_add_highlight(
            &book_id,
            "epubcfi(/6/6)",
            Some("pink"),
            Some("Remote highlight"),
            None,
            &db,
        )
        .unwrap();
        publish_cycle(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        hl.id
    };

    // 4. Open restored backup: M3a automatically rotates W1 -> W2 on missing token!
    let db_restored = Db::init(dir_backup.path()).unwrap();
    let w2 = load_local_state(&db_restored).unwrap().writer_id;
    assert_ne!(w2, w1);

    // User adds a local bookmark on the restored DB and publishes.
    let local_bm =
        bookmarks::do_add_bookmark(&book_id, "epubcfi(/6/8)", Some("Restored BM"), &db_restored)
            .unwrap();
    let tok_restored = bind_destination(
        &db_restored,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let cyc = publish_cycle(
        &db_restored,
        &tok_restored,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    match cyc {
        PublishCycleOutcome::StagedPendingConfirmation {
            remote_check,
            writer_id,
            generation: 1,
            ..
        } => {
            assert_eq!(writer_id, w2);
            assert_eq!(remote_check.merged_remote_generations, vec![(w1, 2)]);
        }
        other => panic!("expected reconciled W2 Gen 1, got {other:?}"),
    }
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_restored,
        &tok_restored,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // Both restored SQLite history AND full reconstructed provider state retain both branches!
    let restored_state = load_replica_state(&db_restored).unwrap();
    assert_eq!(
        restored_state.books[&book_id].title.grouped_values()[0].value,
        "Title Gen2 Remote"
    );
    assert!(restored_state.highlights.contains_key(&remote_hl_id));
    assert!(restored_state.bookmarks.contains_key(&local_bm.id));

    let (provider_view, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert_eq!(provider_view, restored_state);
}

#[test]
fn disconnect_reconnect_account_change_and_stale_callbacks_fail_closed() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("acct.epub");
    write_fixture_epub(&src, "Account Book", "Author", "acct-body", false);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();

    let dest1 = test_dest("acct-1", "lib-1");
    let dest2 = test_dest("acct-2", "lib-2");
    let tok1 = bind_destination(
        &db,
        dest1.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert_eq!(tok1.binding_epoch, 1);

    // Cannot bind a second destination while dest1 is active.
    assert!(matches!(
        bind_destination(
            &db,
            dest2.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        ),
        Err(DurablePublishError::AnotherDestinationActive { .. })
    ));

    let mut provider = SimulatedProvider::new();
    let cyc1 = publish_cycle(
        &db,
        &tok1,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    let (writer_id, gen1_key) = match cyc1 {
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation: 1,
            manifest_key,
            ..
        } => (writer_id, manifest_key),
        other => panic!("expected StagedPendingConfirmation, got {other:?}"),
    };
    provider.confirm_all_staged().unwrap();

    // Disconnect BEFORE Gen 1 callback is delivered!
    disconnect_destination(&db, &tok1).unwrap();
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Disconnected);
    assert!(load_active_destination(&db).unwrap().is_none());

    // Local edits while disconnected continue recording in M3a!
    let offline_bm = bookmarks::do_add_bookmark(&book.id, "epubcfi(/6/9)", Some("Offline"), &db)
        .unwrap();

    // Stale callback with pre-disconnect token MUST fail closed!
    let stale_cb = ConfirmationCallback {
        token: tok1.clone(),
        observed_account_id: "acct-1".to_string(),
        writer_id,
        generation: 1,
        object_key: gen1_key.clone(),
    };
    assert!(matches!(
        deliver_confirmation_callback(
            &db,
            &stale_cb,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        ),
        Err(DurablePublishError::StaleCallback { .. })
    ));
    assert!(load_staged_generation_summary(&db, &dest1).unwrap().is_some());

    // Reconnect same destination -> increments epoch (1 -> 2 on disconnect -> 3 on reconnect).
    let tok3 = bind_destination(
        &db,
        dest1.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert_eq!(tok3.binding_epoch, 3);
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Active);

    // Pre-disconnect callback STILL rejected even after reconnect!
    assert!(matches!(
        deliver_confirmation_callback(
            &db,
            &stale_cb,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        ),
        Err(DurablePublishError::StaleCallback { .. })
    ));

    // Callback with wrong observed account or wrong generation fails closed!
    let wrong_acct_cb = ConfirmationCallback {
        token: tok3.clone(),
        observed_account_id: "acct-2".to_string(),
        writer_id,
        generation: 1,
        object_key: gen1_key.clone(),
    };
    assert!(matches!(
        deliver_confirmation_callback(
            &db,
            &wrong_acct_cb,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        ),
        Err(DurablePublishError::StaleCallback { .. })
    ));

    // Valid callback with tok3 confirms Gen 1; offline_bm stays pending for Gen 2!
    let valid_cb = ConfirmationCallback {
        token: tok3.clone(),
        observed_account_id: "acct-1".to_string(),
        writer_id,
        generation: 1,
        object_key: gen1_key,
    };
    assert!(matches!(
        deliver_confirmation_callback(
            &db,
            &valid_cb,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap(),
        ConfirmOutcome::Confirmed { generation: 1, .. }
    ));
    let dirty_after_gen1 = list_dirty_revisions(&db).unwrap();
    assert!(dirty_after_gen1
        .iter()
        .any(|d| d.domain == SyncDomain::Bookmarks && d.entity_id == offline_bm.id));

    // Stage Gen 2, then simulate provider account switch to "acct-2"!
    publish_cycle(
        &db,
        &tok3,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();

    let change = handle_account_change(&db, "simulator", Some("acct-2")).unwrap();
    assert_eq!(
        change,
        AccountChangeOutcome::PausedMismatch {
            previous_account: "acct-1".to_string(),
            observed_account: Some("acct-2".to_string()),
        }
    );
    assert_eq!(
        load_destination(&db, &dest1).unwrap().unwrap().status,
        DestinationStatus::PausedAccountMismatch
    );

    // Old tok3 cannot confirm or publish while account mismatch is paused.
    assert!(matches!(
        observe_and_confirm_staged(
            &db,
            &tok3,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            Some("acct-1"),
        ),
        Err(DurablePublishError::StaleBinding { .. })
    ));
    // Cannot resume dest1 under acct-2.
    assert!(matches!(
        resume_destination_if_account_matches(
            &db,
            &dest1,
            "acct-2",
            PublicationRuntimeMode::OfflineSimulator,
        ),
        Err(DurablePublishError::AccountMismatch { .. })
    ));

    // When acct-1 returns, resume gives fresh epoch and finishes Gen 2 cleanly!
    let tok5 = resume_destination_if_account_matches(
        &db,
        &dest1,
        "acct-1",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert!(tok5.binding_epoch > tok3.binding_epoch);
    assert!(matches!(
        observe_and_confirm_staged(
            &db,
            &tok5,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            Some("acct-1"),
        )
        .unwrap(),
        ConfirmOutcome::Confirmed { generation: 2, .. }
    ));
    assert!(list_dirty_revisions(&db).unwrap().is_empty());
}

#[test]
fn partial_visibility_and_unsupported_remote_format_or_protection_mode_fail_closed() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("vis.epub");
    write_fixture_epub(&src, "Vis Book", "Author", "vis-body", false);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
    let dest = test_dest("acct-vis", "lib-vis");
    let tok = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Confirm Gen 1 and Gen 2.
    publish_cycle(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    books::do_update_reading_progress(&book.id, 30, Some("epubcfi(/6/6)"), &db).unwrap();
    publish_cycle(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    let w1 = load_local_state(&db).unwrap().writer_id;
    let gen2_key = ObjectKey::manifest(dest.library_id.clone(), w1, 2).unwrap();

    // Partial visibility: hide Gen 2 so list_prefix shows only Gen 1.
    // Must NOT false-fork; must monotonically allocate Gen 3!
    provider.hide_key(gen2_key.clone());
    books::do_update_reading_progress(&book.id, 60, Some("epubcfi(/6/10)"), &db).unwrap();
    let cyc3 = publish_cycle(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(matches!(
        cyc3,
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation: 3,
            ..
        } if writer_id == w1
    ));
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    provider.reveal_key(&gen2_key);

    // Unsupported future format version (v3 with unknown extra field) pauses fail-closed!
    let future_writer = WriterId::from_uuid(Uuid::new_v4());
    let future_key = ObjectKey::manifest(dest.library_id.clone(), future_writer, 1).unwrap();
    let future_bytes = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":3,"future_feature":true,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        dest.library_id.as_str(),
        future_writer
    )
    .into_bytes();
    provider
        .inject_remote_object(future_key.clone(), future_bytes)
        .unwrap();

    books::do_update_reading_progress(&book.id, 70, Some("epubcfi(/6/12)"), &db).unwrap();
    let err_v3 = publish_cycle(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap_err();
    assert!(matches!(
        err_v3,
        DurablePublishError::RemoteFormatUnsupported { .. }
    ));
    assert_eq!(
        load_destination(&db, &dest).unwrap().unwrap().status,
        DestinationStatus::PausedUnsupported
    );

    // Unsupported protection mode on a fresh destination also pauses fail-closed!
    let dest_e2ee = test_dest("acct-e2ee", "lib-e2ee");
    let tok_e2ee = bind_destination(
        &db,
        dest_e2ee.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider2 = SimulatedProvider::new();
    let e2ee_writer = WriterId::from_uuid(Uuid::new_v4());
    let e2ee_key = ObjectKey::manifest(dest_e2ee.library_id.clone(), e2ee_writer, 1).unwrap();
    let e2ee_bytes = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":2,"generation":1,"key_wrap":"x25519","library_id":"{}","protection_mode":"e2ee_v1","writer_id":"{}"}}"#,
        dest_e2ee.library_id.as_str(),
        e2ee_writer
    )
    .into_bytes();
    provider2
        .inject_remote_object(e2ee_key, e2ee_bytes)
        .unwrap();

    let err_mode = publish_cycle(
        &db,
        &tok_e2ee,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider2,
    )
    .unwrap_err();
    assert!(matches!(
        err_mode,
        DurablePublishError::RemoteFormatUnsupported { .. }
    ));
    assert_eq!(
        load_destination(&db, &dest_e2ee).unwrap().unwrap().status,
        DestinationStatus::PausedUnsupported
    );
}

#[test]
fn multi_destination_isolation_and_deleted_before_first_stage_and_divergent_receipt_fork() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    // 1. Import Book X, then delete it BEFORE any staging has ever occurred.
    let src_x = dir.path().join("never_staged.epub");
    write_fixture_epub(&src_x, "Never Staged", "Author", "never-staged", true);
    let book_x = books::do_import_epub(src_x.to_str().unwrap(), &db).unwrap();
    books::do_delete_book(&book_x.id, &db).unwrap();
    assert!(!db.resolve_path(&book_x.file_path).exists());

    // Also import a live Book Y.
    let src_y = dir.path().join("live_y.epub");
    write_fixture_epub(&src_y, "Live Y", "Author", "live-y", false);
    let book_y = books::do_import_epub(src_y.to_str().unwrap(), &db).unwrap();

    // Bind Destination 1 and publish Gen 1 -> carries deleted Book X without needing its gone file!
    let dest1 = test_dest("acct-1", "lib-one");
    let tok1 = bind_destination(
        &db,
        dest1.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider1 = SimulatedProvider::new();
    let cyc1 = publish_cycle(
        &db,
        &tok1,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider1,
    )
    .unwrap();
    assert!(matches!(
        cyc1,
        PublishCycleOutcome::StagedPendingConfirmation {
            generation: 1,
            pinned_blob_reads: 1,
            ..
        }
    ));
    provider1.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db,
        &tok1,
        PublicationRuntimeMode::OfflineSimulator,
        &provider1,
        None,
    )
    .unwrap();
    assert!(list_dirty_revisions(&db).unwrap().is_empty());

    let (view1, _) = reconstruct_library_view(&provider1, &dest1.library_id).unwrap();
    assert!(view1.books.contains_key(&book_x.id));
    assert!(!view1.project().books.contains_key(&book_x.id));
    assert!(view1.project().books.contains_key(&book_y.id));

    // 2. Disconnect dest1 and bind a completely separate Destination 2 (different account & library):
    //    dest2 must NOT inherit dest1's known blobs or confirmed generations and must publish full Gen 1!
    disconnect_destination(&db, &tok1).unwrap();
    let dest2 = test_dest("acct-2", "lib-two");
    // Transition capture_state back to Active via reconnect or direct capture::set_connected before new bind.
    crate::sync::capture::set_connected(&db).unwrap();
    let tok2 = bind_destination(
        &db,
        dest2.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider2 = SimulatedProvider::new();
    let cyc2 = publish_cycle(
        &db,
        &tok2,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider2,
    )
    .unwrap();
    assert!(matches!(
        cyc2,
        PublishCycleOutcome::StagedPendingConfirmation {
            generation: 1,
            pinned_blob_reads: 1,
            ..
        }
    ));
    provider2.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db,
        &tok2,
        PublicationRuntimeMode::OfflineSimulator,
        &provider2,
        None,
    )
    .unwrap();
    let (view2, _) = reconstruct_library_view(&provider2, &dest2.library_id).unwrap();
    assert_eq!(view2, load_replica_state(&db).unwrap());

    // 3. Divergent remote digest at an already-confirmed generation (Gen 1 on provider2 replaced
    //    with a different valid manifest for the same writer): must detect fork and rotate BEFORE publishing!
    let w_before = load_local_state(&db).unwrap().writer_id;
    let mut tampered_provider = SimulatedProvider::new();
    let divergent_manifest_key = ObjectKey::manifest(dest2.library_id.clone(), w_before, 1).unwrap();
    let divergent_manifest_bytes = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":2,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        dest2.library_id.as_str(),
        w_before
    )
    .into_bytes();
    tampered_provider
        .inject_remote_object(divergent_manifest_key, divergent_manifest_bytes)
        .unwrap();

    books::do_update_reading_progress(&book_y.id, 55, Some("epubcfi(/6/10)"), &db).unwrap();
    let check = check_remote_compatibility_and_forks(
        &db,
        &tok2,
        PublicationRuntimeMode::OfflineSimulator,
        &tampered_provider,
    )
    .unwrap();
    assert_eq!(check.rotated_from, Some(w_before));
    assert_ne!(check.active_writer, w_before);
    assert!(check
        .fork_reason
        .as_deref()
        .is_some_and(|r| r.contains("divergent remote digest")));
}

#[test]
fn corrupt_or_sqlite_header_local_blob_fails_closed_without_persisting_staged_rows() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("good.epub");
    write_fixture_epub(&src, "Corrupt Target", "Author", "good-body", false);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();

    // Overwrite the stored book file on disk with raw SQLite magic bytes of matching or divergent content.
    let abs_book = db.resolve_path(&book.file_path);
    fs::write(&abs_book, b"SQLite format 3\0tampered-content").unwrap();

    let dest = test_dest("acct-corrupt", "lib-corrupt");
    let tok = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let provider = SimulatedProvider::new();

    let err = stage_or_resume_local(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        DurablePublishError::Publish(
            PublishError::LocalBlobMismatch { .. }
                | PublishError::Format(crate::sync::format::FormatError::ForbiddenDatabaseBlob { .. })
        )
    ));
    assert!(load_staged_generation_summary(&db, &dest).unwrap().is_none());
    assert!(load_destination_writer(&db, &dest, load_local_state(&db).unwrap().writer_id)
        .unwrap()
        .is_none());
}

#[test]
fn finding_1_relayed_peer_fork_preserves_local_edit_and_direct_upload_guards_v3() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let dir_peer = TempDir::new().unwrap();
    let dest = test_dest("acct-f1", "lib-f1");
    let mut provider = SimulatedProvider::new();

    // 1. Seed Clone A at W1/G1.
    let (w1, book_id) = {
        let db_a = Db::init(dir_a.path()).unwrap();
        capture_initial_library(&db_a).unwrap();
        let src = dir_a.path().join("f1.epub");
        write_fixture_epub(&src, "Base Title", "Author", "f1-body", false);
        let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
        let tok = bind_destination(
            &db_a,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db_a, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db_a, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();
        let w1 = load_local_state(&db_a).unwrap().writer_id;
        checkpoint_and_drop(db_a);
        (w1, book.id)
    };

    // Clone A -> B (including install token, identical writer W1).
    copy_dir_recursive(dir_a.path(), dir_b.path(), true);

    // Clone A makes TWO title edits and publishes W1/G2.
    let db_a = Db::init(dir_a.path()).unwrap();
    let tok_a = bind_destination(
        &db_a,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    books::do_update_book(&book_id, Some("Clone A Step 1"), None, None, None, &db_a).unwrap();
    books::do_update_book(&book_id, Some("Clone A Step 2"), None, None, None, &db_a).unwrap();
    publish_cycle(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();

    // Separate peer W2 merges W1/G2 and republishes A's full view under W2/G1.
    let db_peer = Db::init(dir_peer.path()).unwrap();
    capture_initial_library(&db_peer).unwrap();
    let tok_peer = bind_destination(
        &db_peer,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    merge_verified_remote_peer(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        w1,
    )
    .unwrap();
    let peer_writer = load_local_state(&db_peer).unwrap().writer_id;
    publish_cycle(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // Hide W1/G2 so ONLY peer W2/G1 relays Clone A's W1 history!
    let w1_g2_key = ObjectKey::manifest(dest.library_id.clone(), w1, 2).unwrap();
    provider.hide_key(w1_g2_key.clone());

    // Clone B makes ONE local title edit (lower counter than Clone A Step 2!).
    let db_b = Db::init(dir_b.path()).unwrap();
    let tok_b = bind_destination(
        &db_b,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    books::do_update_book(&book_id, Some("Clone B Local"), None, None, None, &db_b).unwrap();

    // Merging W2 into B MUST detect the relayed W1 fork BEFORE merge_into,
    // rotate B off W1, and retain BOTH Clone A Step 2 AND Clone B Local!
    merge_verified_remote_peer(
        &db_b,
        &tok_b,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        peer_writer,
    )
    .unwrap();
    assert_ne!(load_local_state(&db_b).unwrap().writer_id, w1);

    let b_titles: Vec<String> = load_replica_state(&db_b).unwrap().books[&book_id]
        .title
        .grouped_values()
        .into_iter()
        .map(|g| g.value)
        .collect();
    assert!(b_titles.contains(&"Clone A Step 2".to_string()));
    assert!(b_titles.contains(&"Clone B Local".to_string()));

    // Part 2: Direct call to upload_staged_to_provider MUST refuse to upload
    // when a v3 remote manifest is visible!
    let dir_v3 = TempDir::new().unwrap();
    let db_v3 = Db::init(dir_v3.path()).unwrap();
    capture_initial_library(&db_v3).unwrap();
    let src_v3 = dir_v3.path().join("v3.epub");
    write_fixture_epub(&src_v3, "Blocked Upload", "Author", "v3-body", false);
    books::do_import_epub(src_v3.to_str().unwrap(), &db_v3).unwrap();
    let dest_v3 = test_dest("acct-v3-up", "lib-v3-up");
    let tok_v3 = bind_destination(
        &db_v3,
        dest_v3.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider_v3 = SimulatedProvider::new();
    stage_or_resume_local(
        &db_v3,
        &tok_v3,
        PublicationRuntimeMode::OfflineSimulator,
        &provider_v3,
    )
    .unwrap();

    // Peer injects a v3 manifest BEFORE direct upload_staged_to_provider runs.
    let v3_writer = WriterId::from_uuid(Uuid::new_v4());
    let v3_key = ObjectKey::manifest(dest_v3.library_id.clone(), v3_writer, 1).unwrap();
    let v3_bytes = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":3,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        dest_v3.library_id.as_str(),
        v3_writer
    )
    .into_bytes();
    provider_v3.inject_remote_object(v3_key, v3_bytes).unwrap();
    provider_v3.clear_ops();

    let up_err = upload_staged_to_provider(
        &db_v3,
        &tok_v3,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider_v3,
    )
    .unwrap_err();
    assert!(matches!(up_err, DurablePublishError::RemoteFormatUnsupported { .. }));
    assert!(provider_v3.newly_staged_keys().is_empty());
    assert_eq!(
        load_destination(&db_v3, &dest_v3).unwrap().unwrap().status,
        DestinationStatus::PausedUnsupported
    );
}

#[test]
fn finding_2_restore_without_token_after_remote_confirm_credits_once_with_concurrent_edits() {
    // Variant A: single review staged, confirmed remotely, closed before local
    // observation, reopened without `.sync-install-token` -> total MUST stay 1!
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-f2a", "lib-f2a");
        let mut provider = SimulatedProvider::new();

        let (vw_id, w1) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("f2a.epub");
            write_fixture_epub(&src, "Review Book", "Author", "f2a-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "exact", "precise", None, None, None, &db)
                .unwrap();
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();

            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            // Confirm remotely, then close WITHOUT calling observe_and_confirm_staged!
            provider.confirm_all_staged().unwrap();
            let w1 = load_local_state(&db).unwrap().writer_id;
            checkpoint_and_drop(db);
            (vw.id, w1)
        };

        // Remove `.sync-install-token` to simulate backup restore.
        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        assert_ne!(load_local_state(&db2).unwrap().writer_id, w1);

        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let cyc = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(cyc, PublishCycleOutcome::UpToDate { .. }));
        assert!(list_dirty_revisions(&db2).unwrap().is_empty());
        assert_eq!(load_replica_state(&db2).unwrap().vocab_words[&vw_id].reviews.total(), 1);
        let (remote_view, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote_view.vocab_words[&vw_id].reviews.total(), 1);
    }

    // Variant B: staged 1 review + title "T1", then BEFORE close user makes 1 MORE
    // review AND edits title to "T2", provider confirms W1/G1 (1 review + "T1"),
    // reopen WITHOUT `.sync-install-token`, user also adds 1 MORE review + title "T3"
    // under W2, then publish -> exact total 3 reviews and single clean title "T3"!
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-f2b", "lib-f2b");
        let mut provider = SimulatedProvider::new();

        let (book_id, vw_id, w1) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("f2b.epub");
            write_fixture_epub(&src, "T1", "Author", "f2b-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "delta", "change", None, None, None, &db)
                .unwrap();
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();

            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            // Concurrent edits BEFORE close while W1/G1 is in flight!
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            books::do_update_book(&book.id, Some("T2"), None, None, None, &db).unwrap();

            provider.confirm_all_staged().unwrap();
            let w1 = load_local_state(&db).unwrap().writer_id;
            checkpoint_and_drop(db);
            (book.id, vw.id, w1)
        };

        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        let w2 = load_local_state(&db2).unwrap().writer_id;
        assert_ne!(w2, w1);

        // Additional concurrent review + same-field edit AFTER restore rotation!
        vocab::do_update_vocab_mastery(&vw_id, "mastered", None, &db2).unwrap();
        books::do_update_book(&book_id, Some("T3"), None, None, None, &db2).unwrap();

        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(
            &db2,
            &tok2,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();

        let local = load_replica_state(&db2).unwrap();
        assert_eq!(local.vocab_words[&vw_id].reviews.total(), 3);
        assert_eq!(local.books[&book_id].title.grouped_values().len(), 1);
        assert_eq!(local.books[&book_id].title.grouped_values()[0].value, "T3");

        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote.vocab_words[&vw_id].reviews.total(), 3);
        assert_eq!(remote.vocab_words[&vw_id].reviews.writer_increments.get(&w1), Some(&1));
        assert_eq!(remote.vocab_words[&vw_id].reviews.writer_increments.get(&w2), Some(&2));
        assert_eq!(remote.books[&book_id].title.grouped_values().len(), 1);
        assert_eq!(remote.books[&book_id].title.grouped_values()[0].value, "T3");
    }
}

#[test]
fn finding_3_hidden_competing_skipped_generation_fails_closed_and_reconciles_directly() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let dest = test_dest("acct-f3", "lib-f3");
    let mut provider = SimulatedProvider::new();

    // 1. Confirm W1/G1 on A, clone A -> B with install token.
    let (w1, book_id) = {
        let db_a = Db::init(dir_a.path()).unwrap();
        capture_initial_library(&db_a).unwrap();
        let src = dir_a.path().join("base.epub");
        write_fixture_epub(&src, "Old Title", "Author", "f3-base", false);
        let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
        let tok = bind_destination(
            &db_a,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db_a, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db_a, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();
        let w1 = load_local_state(&db_a).unwrap().writer_id;
        checkpoint_and_drop(db_a);
        (w1, book.id)
    };
    copy_dir_recursive(dir_a.path(), dir_b.path(), true);

    // 2. B locally stages an unpublished import in W1/G2, deletes it, and
    //    locally replaces G2 with G3 (so G2 is an abandoned skipped slot!).
    let db_b = Db::init(dir_b.path()).unwrap();
    let tok_b = bind_destination(
        &db_b,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let tmp_src = dir_b.path().join("ephemeral.epub");
    write_fixture_epub(&tmp_src, "Temp Import", "Author", "f3-temp", false);
    let tmp_book = books::do_import_epub(tmp_src.to_str().unwrap(), &db_b).unwrap();
    let StageLocalOutcome::StagedNew { summary: g2_sum, .. } = stage_or_resume_local(
        &db_b,
        &tok_b,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap()
    else {
        panic!("expected W1/G2 staged");
    };
    assert_eq!(g2_sum.generation, 2);
    books::do_delete_book(&tmp_book.id, &db_b).unwrap();
    let StageLocalOutcome::StagedNew {
        summary: g3_sum,
        abandoned_invalidated_generation,
        ..
    } = stage_or_resume_local(
        &db_b,
        &tok_b,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap()
    else {
        panic!("expected W1/G3 staged");
    };
    assert_eq!(abandoned_invalidated_generation, Some(2));
    assert_eq!(g3_sum.generation, 3);

    // 3. Clone A edits title to "Clone A New Title" and publishes/confirms W1/G2!
    let db_a = Db::init(dir_a.path()).unwrap();
    let tok_a = bind_destination(
        &db_a,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    books::do_update_book(&book_id, Some("Clone A New Title"), None, None, None, &db_a).unwrap();
    publish_cycle(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();

    // 4. Hide W1/G2 from list_prefix/get! Before publishing W1/G3 past skipped G2,
    //    B MUST detect occupied G2 via confirmation_status and FAIL CLOSED!
    let w1_g2_key = ObjectKey::manifest(dest.library_id.clone(), w1, 2).unwrap();
    let w1_g3_key = ObjectKey::manifest(dest.library_id.clone(), w1, 3).unwrap();
    provider.hide_key(w1_g2_key.clone());

    let err = publish_cycle(&db_b, &tok_b, PublicationRuntimeMode::OfflineSimulator, &mut provider)
        .unwrap_err();
    assert!(matches!(
        err,
        DurablePublishError::CompetingGenerationUnavailable { .. }
    ));
    assert!(
        provider.head(&w1_g3_key).unwrap().is_none(),
        "must not publish W1/G3 past a hidden competing W1/G2"
    );

    // 5. Reveal W1/G2: B reconciles W1/G2 directly, rotates W1 -> W2, merges
    //    "Clone A New Title", and publishes W2/G1!
    provider.reveal_key(&w1_g2_key);
    let cyc = publish_cycle(&db_b, &tok_b, PublicationRuntimeMode::OfflineSimulator, &mut provider)
        .unwrap();
    assert!(matches!(
        cyc,
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation: 1,
            ..
        } if writer_id != w1
    ));
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db_b, &tok_b, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();

    assert_eq!(
        load_replica_state(&db_b).unwrap().books[&book_id].title.grouped_values()[0].value,
        "Clone A New Title"
    );
    let (fresh, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert_eq!(
        fresh.books[&book_id].title.grouped_values()[0].value,
        "Clone A New Title"
    );

    // 6. Also verify direct reconciliation when a lower conflicting generation
    //    (G2) appears AFTER a higher self-confirmed generation (G3) already
    //    shadowed it on the provider: B must reconstruct G2 directly (not G3!),
    //    rotate, AND publish W_new/G1 (not UpToDate!) so fresh readers recover it.
    let dir_s1 = TempDir::new().unwrap();
    let dir_s2 = TempDir::new().unwrap();
    let dest_s = test_dest("acct-f3-shadow", "lib-f3-shadow");
    let mut prov_s = SimulatedProvider::new();
    let (ws1, s_book_id) = {
        let db1 = Db::init(dir_s1.path()).unwrap();
        capture_initial_library(&db1).unwrap();
        let src = dir_s1.path().join("s.epub");
        write_fixture_epub(&src, "Original Shadow", "Author", "f3-shadow", false);
        let book = books::do_import_epub(src.to_str().unwrap(), &db1).unwrap();
        let tok = bind_destination(
            &db1,
            dest_s.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db1, &tok, PublicationRuntimeMode::OfflineSimulator, &mut prov_s).unwrap();
        prov_s.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db1, &tok, PublicationRuntimeMode::OfflineSimulator, &prov_s, None)
            .unwrap();
        let w = load_local_state(&db1).unwrap().writer_id;
        checkpoint_and_drop(db1);
        (w, book.id)
    };
    copy_dir_recursive(dir_s1.path(), dir_s2.path(), true);

    // Clone s2 abandons G2 and confirms G3 FIRST (before Clone s1's G2 arrives remotely).
    let db_s2 = Db::init(dir_s2.path()).unwrap();
    let tok_s2 = bind_destination(
        &db_s2,
        dest_s.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let tmp_s = dir_s2.path().join("tmp_s.epub");
    write_fixture_epub(&tmp_s, "Drop Me", "Author", "f3-drop", false);
    let tmp_b = books::do_import_epub(tmp_s.to_str().unwrap(), &db_s2).unwrap();
    stage_or_resume_local(&db_s2, &tok_s2, PublicationRuntimeMode::OfflineSimulator, &prov_s).unwrap();
    books::do_delete_book(&tmp_b.id, &db_s2).unwrap();
    publish_cycle(&db_s2, &tok_s2, PublicationRuntimeMode::OfflineSimulator, &mut prov_s).unwrap();
    prov_s.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db_s2, &tok_s2, PublicationRuntimeMode::OfflineSimulator, &prov_s, None)
        .unwrap();

    // Clone s1 (offline against its own copy of prov before seeing G3) produces
    // competing G2 with "Shadowed Winner" and we inject its confirmed objects into prov_s.
    let db_s1 = Db::init(dir_s1.path()).unwrap();
    let tok_s1 = bind_destination(
        &db_s1,
        dest_s.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    books::do_update_book(&s_book_id, Some("Shadowed Winner"), None, None, None, &db_s1).unwrap();
    let mut offline_prov = SimulatedProvider::new();
    let StageLocalOutcome::StagedNew { .. } = stage_or_resume_local(
        &db_s1,
        &tok_s1,
        PublicationRuntimeMode::OfflineSimulator,
        &offline_prov,
    )
    .unwrap()
    else {
        panic!("expected offline G2");
    };
    upload_staged_to_provider(
        &db_s1,
        &tok_s1,
        PublicationRuntimeMode::OfflineSimulator,
        &mut offline_prov,
    )
    .unwrap();
    offline_prov.confirm_all_staged().unwrap();
    for key in offline_prov.confirmed_keys() {
        let bytes = offline_prov.get(&key).unwrap();
        let _ = prov_s.inject_remote_object(key, bytes);
    }

    // Now s2 (with zero local dirty edits!) runs publish_cycle: MUST reconcile
    // shadowed G2 directly, rotate off ws1, and publish ws2/G1 (NOT UpToDate!).
    assert!(list_dirty_revisions(&db_s2).unwrap().is_empty());
    let rescue = publish_cycle(&db_s2, &tok_s2, PublicationRuntimeMode::OfflineSimulator, &mut prov_s)
        .unwrap();
    assert!(matches!(
        rescue,
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation: 1,
            ..
        } if writer_id != ws1
    ));
    prov_s.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db_s2, &tok_s2, PublicationRuntimeMode::OfflineSimulator, &prov_s, None)
        .unwrap();

    let (rescued_view, _) = reconstruct_library_view(&prov_s, &dest_s.library_id).unwrap();
    assert_eq!(
        rescued_view.books[&s_book_id].title.grouped_values()[0].value,
        "Shadowed Winner"
    );
}

#[test]
fn finding_4_per_destination_sync_tracking_and_blocking_overlapping_stages() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("f4.epub");
    write_fixture_epub(&src, "Title Old", "Author", "f4-body", false);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
    let vw = vocab::do_add_vocab_word(&book.id, "dest", "target", None, None, None, &db).unwrap();

    let dest_a = test_dest("acct-a", "lib-a");
    let dest_b = test_dest("acct-b", "lib-b");
    let mut prov_a = SimulatedProvider::new();
    let mut prov_b = SimulatedProvider::new();

    // 4A: Confirm Dest A with "Title Old".
    let tok_a1 = bind_destination(
        &db,
        dest_a.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    publish_cycle(&db, &tok_a1, PublicationRuntimeMode::OfflineSimulator, &mut prov_a).unwrap();
    prov_a.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db, &tok_a1, PublicationRuntimeMode::OfflineSimulator, &prov_a, None)
        .unwrap();

    // Pause A on account change, bind B, edit title to "Title New" and confirm B.
    handle_account_change(&db, "simulator", Some("acct-b")).unwrap();
    let tok_b1 = bind_destination(
        &db,
        dest_b.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    books::do_update_book(&book.id, Some("Title New"), None, None, None, &db).unwrap();
    publish_cycle(&db, &tok_b1, PublicationRuntimeMode::OfflineSimulator, &mut prov_b).unwrap();
    prov_b.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db, &tok_b1, PublicationRuntimeMode::OfflineSimulator, &prov_b, None)
        .unwrap();
    assert!(list_dirty_revisions(&db).unwrap().is_empty());

    // Pause B and resume A -> A MUST detect it is behind "Title New" and publish!
    handle_account_change(&db, "simulator", Some("acct-a")).unwrap();
    let tok_a2 = resume_destination_if_account_matches(
        &db,
        &dest_a,
        "acct-a",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let cyc_a2 = publish_cycle(&db, &tok_a2, PublicationRuntimeMode::OfflineSimulator, &mut prov_a)
        .unwrap();
    assert!(matches!(
        cyc_a2,
        PublishCycleOutcome::StagedPendingConfirmation { generation: 2, .. }
    ));
    prov_a.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db, &tok_a2, PublicationRuntimeMode::OfflineSimulator, &prov_a, None)
        .unwrap();
    let (view_a, _) = reconstruct_library_view(&prov_a, &dest_a.library_id).unwrap();
    assert_eq!(view_a.books[&book.id].title.grouped_values()[0].value, "Title New");

    // 4B: Leave Dest A's 1-review stage remotely confirmed but unobserved, then
    //     pause A -> binding B MUST fail closed with OtherDestinationHasUnresolvedStage!
    vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
    publish_cycle(&db, &tok_a2, PublicationRuntimeMode::OfflineSimulator, &mut prov_a).unwrap();
    prov_a.confirm_all_staged().unwrap();
    handle_account_change(&db, "simulator", Some("acct-b")).unwrap();

    let blocked = resume_destination_if_account_matches(
        &db,
        &dest_b,
        "acct-b",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap_err();
    assert!(matches!(
        blocked,
        DurablePublishError::OtherDestinationHasUnresolvedStage { .. }
    ));

    // Resuming A, adding a 2nd review, and observing A's stage keeps delta = 1!
    let tok_a3 = resume_destination_if_account_matches(
        &db,
        &dest_a,
        "acct-a",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "mastered", None, &db).unwrap();
    let conf_a3 = observe_and_confirm_staged(
        &db,
        &tok_a3,
        PublicationRuntimeMode::OfflineSimulator,
        &prov_a,
        None,
    )
    .unwrap();
    assert!(matches!(conf_a3, ConfirmOutcome::Confirmed { generation: 3, .. }));
    let dirty_rev = list_dirty_revisions(&db)
        .unwrap()
        .into_iter()
        .find(|d| d.domain == SyncDomain::VocabWords && d.field == "reviews")
        .expect("2nd review delta must survive observing A's 1-review stage");
    assert_eq!(dirty_rev.unpublished_review_delta, 1);

    // A submitted stage on a paused destination MUST NOT be blindly discarded
    // without provider resolution (prevents losing provenance across restore!).
    publish_cycle(&db, &tok_a3, PublicationRuntimeMode::OfflineSimulator, &mut prov_a).unwrap();
    handle_account_change(&db, "simulator", Some("acct-b")).unwrap();
    assert!(matches!(
        abandon_paused_staged_generation(&db, &dest_a),
        Err(DurablePublishError::PriorStagePendingResolution { generation: 4, .. })
    ));
    assert!(load_staged_generation_summary(&db, &dest_a).unwrap().is_some());
    assert!(matches!(
        resume_destination_if_account_matches(
            &db,
            &dest_b,
            "acct-b",
            PublicationRuntimeMode::OfflineSimulator,
        ),
        Err(DurablePublishError::OtherDestinationHasUnresolvedStage { .. })
    ));

    // Resolve G4 against prov_a first; then a purely local unsubmitted G5 can
    // be safely discarded when paused to unblock switching to dest_b.
    let tok_a4 = resume_destination_if_account_matches(
        &db,
        &dest_a,
        "acct-a",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    prov_a.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db, &tok_a4, PublicationRuntimeMode::OfflineSimulator, &prov_a, None)
        .unwrap();
    books::do_update_book(&book.id, Some("Local Only Draft"), None, None, None, &db).unwrap();
    let StageLocalOutcome::StagedNew { .. } = stage_or_resume_local(
        &db,
        &tok_a4,
        PublicationRuntimeMode::OfflineSimulator,
        &prov_a,
    )
    .unwrap()
    else {
        panic!("expected local-only G5 staged");
    };
    handle_account_change(&db, "simulator", Some("acct-b")).unwrap();
    let abandoned = abandon_paused_staged_generation(&db, &dest_a).unwrap();
    assert_eq!(abandoned, Some(5));
    let _tok_b2 = resume_destination_if_account_matches(
        &db,
        &dest_b,
        "acct-b",
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
}

#[test]
fn finding_5_invalidated_import_after_async_blob_failure_with_pending_manifest() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("f5.epub");
    write_fixture_epub(&src, "Async Fail Delete", "Author", "f5-body", true);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
    let blob_digest = Sha256Digest::parse_canonical(
        &load_replica_state(&db).unwrap().books[&book.id].file_ref.digest,
    )
    .unwrap();

    let dest = test_dest("acct-f5", "lib-f5");
    let tok = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Stage EVERYTHING (blobs, chunks, AND manifest are all Staged!).
    let cyc1 = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
        .unwrap();
    assert!(matches!(
        cyc1,
        PublishCycleOutcome::StagedPendingConfirmation { generation: 1, .. }
    ));

    // Async failure on the book blob while manifest 1 is STILL Staged (unconfirmed).
    let blob_key = ObjectKey::blob(dest.library_id.clone(), blob_digest);
    provider.fail_staged(&blob_key, "async quota error").unwrap();

    // Delete the book and its local file BEFORE confirmation!
    books::do_delete_book(&book.id, &db).unwrap();
    assert!(!db.resolve_path(&book.file_path).exists());

    // Next publish_cycle MUST abandon Gen 1 (never retrying deleted bytes!) and
    // advance to Gen 2 carrying the deletion tombstone.
    provider.clear_ops();
    let cyc2 = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
        .unwrap();
    match cyc2 {
        PublishCycleOutcome::StagedPendingConfirmation {
            generation: 2,
            abandoned_generations,
            pinned_blob_reads: 0,
            ..
        } => {
            assert_eq!(abandoned_generations, vec![1]);
        }
        other => panic!("expected Gen 2 superseding abandoned Gen 1, got {other:?}"),
    }
    assert!(
        !provider.newly_staged_keys().contains(&blob_key),
        "must not retry uploading deleted unpublished book blob"
    );

    // Even if provider confirms ALL staged objects (including the leftover
    // abandoned Gen 1 manifest alongside Gen 2!), Gen 2 wins and Book is DELETED!
    provider.confirm_all_staged().unwrap();
    let conf2 = observe_and_confirm_staged(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    assert!(matches!(conf2, ConfirmOutcome::Confirmed { generation: 2, .. }));

    let (reconstructed, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert!(reconstructed.books.contains_key(&book.id));
    assert!(
        !reconstructed.project().books.contains_key(&book.id),
        "deleted unpublished book must not reconstruct as live"
    );

    // Future check_remote_compatibility_and_forks must NOT false-fork on our own
    // leftover abandoned Gen 1 manifest!
    let check = check_remote_compatibility_and_forks(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap();
    assert_eq!(check.rotated_from, None);
    assert_eq!(check.fork_reason, None);
}

#[test]
fn finding_6_independent_pin_copy_owned_cleanup_and_file_backed_simulator() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("f6.epub");
    write_fixture_epub(&src, "Mutable Source", "Author", "f6-original-bytes", false);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
    let abs_book = db.resolve_path(&book.file_path);
    let original_bytes = fs::read(&abs_book).unwrap();
    let blob_digest = Sha256Digest::from_bytes(&original_bytes);

    let dest = test_dest("acct-f6", "lib-f6");
    let tok = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Stage Gen 1 locally (creates independent copy pin under .sync-staging/blobs/).
    stage_or_resume_local(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider).unwrap();

    // Place an unrelated file in .sync-staging/blobs/ to ensure cleanup ONLY
    // deletes owned retired pins and never sweeps unrelated/in-progress files.
    let unrelated = dir.path().join(".sync-staging/blobs/unrelated-keep.tmp");
    fs::write(&unrelated, b"do not delete me").unwrap();

    // Overwrite the original book file IN PLACE with same-length divergent bytes!
    let mutated = vec![b'X'; original_bytes.len()];
    fs::write(&abs_book, &mutated).unwrap();

    // Upload & confirm MUST succeed using the independent pinned copy and store
    // the exact original bytes in file-backed custody inside SimulatedProvider!
    let blob_key = ObjectKey::blob(dest.library_id.clone(), blob_digest);
    upload_staged_to_provider(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(
        provider.is_file_backed(&blob_key),
        "SimulatedProvider must use bounded file-backed custody for put_immutable_file"
    );
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();

    assert_eq!(provider.get(&blob_key).unwrap(), original_bytes);
    assert!(unrelated.exists(), "owned-only cleanup must preserve unrelated files");
}

#[test]
fn finding_7_confirmed_but_hidden_peer_blob_does_not_block_unrelated_edit() {
    let dir_peer = TempDir::new().unwrap();
    let dir_local = TempDir::new().unwrap();
    let db_peer = Db::init(dir_peer.path()).unwrap();
    let db_local = Db::init(dir_local.path()).unwrap();
    capture_initial_library(&db_peer).unwrap();
    capture_initial_library(&db_local).unwrap();

    let dest = test_dest("acct-f7", "lib-f7");
    let tok_peer = bind_destination(
        &db_peer,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let tok_local = bind_destination(
        &db_local,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Peer imports Book B and confirms W_peer/G1.
    let src_b = dir_peer.path().join("f7_peer.epub");
    write_fixture_epub(&src_b, "Hidden Confirmed Blob", "Author", "f7-peer", false);
    let book_b = books::do_import_epub(src_b.to_str().unwrap(), &db_peer).unwrap();
    let peer_writer = load_local_state(&db_peer).unwrap().writer_id;
    let b_digest = Sha256Digest::parse_canonical(
        &load_replica_state(&db_peer).unwrap().books[&book_b.id].file_ref.digest,
    )
    .unwrap();
    publish_cycle(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_peer,
        &tok_peer,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();

    // Hide ONLY Book B's confirmed blob (head returns None, confirmation_status is Confirmed!).
    let b_blob_key = ObjectKey::blob(dest.library_id.clone(), b_digest);
    provider.hide_key(b_blob_key);

    // Fresh local DB merges peer and creates an unrelated local collection.
    merge_verified_remote_peer(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        peer_writer,
    )
    .unwrap();
    let col = collections::do_create_collection("Reading List", &db_local).unwrap();

    // publish_cycle MUST succeed without MissingLocalBlob!
    let cyc = publish_cycle(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
    )
    .unwrap();
    assert!(matches!(
        cyc,
        PublishCycleOutcome::StagedPendingConfirmation {
            generation: 1,
            pinned_blob_reads: 0,
            ..
        }
    ));
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(
        &db_local,
        &tok_local,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    let (view, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert!(view.collections.contains_key(&col.id));
    assert!(view.project().books.contains_key(&book_b.id));
}

#[test]
fn finding_8_resume_observes_before_retry_and_corrupt_local_staging_fails_closed() {
    // 8A: All objects confirmed remotely + fail_next_put on manifest -> restarted
    //     publish_cycle MUST observe confirmation FIRST and return Confirmed!
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-f8a", "lib-f8a");
        let mut provider = SimulatedProvider::new();

        let manifest_key = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("f8a.epub");
            write_fixture_epub(&src, "Observe First", "Author", "f8a-body", false);
            books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            let PublishCycleOutcome::StagedPendingConfirmation { manifest_key, .. } =
                publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                    .unwrap()
            else {
                panic!("expected StagedPendingConfirmation");
            };
            provider.confirm_all_staged().unwrap();
            checkpoint_and_drop(db);
            manifest_key
        };

        provider.fail_next_put(manifest_key, "should never be called when already confirmed");
        let db2 = Db::init(dir.path()).unwrap();
        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let res = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(res, PublishCycleOutcome::Confirmed { generation: 1, .. }));
        assert!(list_dirty_revisions(&db2).unwrap().is_empty());
    }

    // 8B: Corrupt local staging (empty sync_staged_objects OR tampered manifest_bytes)
    //     MUST fail closed with CorruptState without clearing dirty revisions or saving receipts!
    {
        let dir = TempDir::new().unwrap();
        let db = Db::init(dir.path()).unwrap();
        capture_initial_library(&db).unwrap();
        let src = dir.path().join("f8b.epub");
        write_fixture_epub(&src, "Integrity Check", "Author", "f8b-body", false);
        books::do_import_epub(src.to_str().unwrap(), &db).unwrap();

        let dest = test_dest("acct-f8b", "lib-f8b");
        let tok = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let mut empty_provider = SimulatedProvider::new();
        stage_or_resume_local(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &empty_provider,
        )
        .unwrap();
        let dirty_count_before = list_dirty_revisions(&db).unwrap().len();
        assert!(dirty_count_before >= 4);

        // Tamper 1: corrupt manifest_bytes to "{}" while keeping row metadata.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE sync_staged_generations SET manifest_bytes = ?1", params![b"{}".as_slice()])
                .unwrap();
        }
        assert!(matches!(
            observe_and_confirm_staged(
                &db,
                &tok,
                PublicationRuntimeMode::OfflineSimulator,
                &empty_provider,
                None,
            ),
            Err(DurablePublishError::CorruptState(_))
        ));
        assert!(matches!(
            upload_staged_to_provider(
                &db,
                &tok,
                PublicationRuntimeMode::OfflineSimulator,
                &mut empty_provider,
            ),
            Err(DurablePublishError::CorruptState(_))
        ));
        assert_eq!(list_dirty_revisions(&db).unwrap().len(), dirty_count_before);

        // Tamper 2: delete all sync_staged_objects rows against an empty provider!
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("DELETE FROM sync_staged_objects", []).unwrap();
        }
        assert!(matches!(
            observe_and_confirm_staged(
                &db,
                &tok,
                PublicationRuntimeMode::OfflineSimulator,
                &empty_provider,
                None,
            ),
            Err(DurablePublishError::CorruptState(_))
        ));
        assert_eq!(list_dirty_revisions(&db).unwrap().len(), dirty_count_before);
        assert!(load_destination_writer(&db, &dest, load_local_state(&db).unwrap().writer_id)
            .unwrap()
            .unwrap()
            .last_confirmed_manifest_digest
            .is_none());
    }
}

#[test]
fn r2_finding_1_restore_after_concurrent_book_and_vocab_deletion_does_not_resurrect() {
    let dir = TempDir::new().unwrap();
    let dest = test_dest("acct-r2f1", "lib-r2f1");
    let mut provider = SimulatedProvider::new();

    // 1. Confirm G1 with Book 1 (live, holds vocab word V) and Book 2 (progress 10%).
    let (book1_id, book2_id, vw_id, w1) = {
        let db = Db::init(dir.path()).unwrap();
        capture_initial_library(&db).unwrap();
        let src1 = dir.path().join("r2f1_b1.epub");
        let src2 = dir.path().join("r2f1_b2.epub");
        write_fixture_epub(&src1, "Book One", "Author", "r2f1-b1", false);
        write_fixture_epub(&src2, "Book Two Old", "Author", "r2f1-b2", false);
        let b1 = books::do_import_epub(src1.to_str().unwrap(), &db).unwrap();
        let b2 = books::do_import_epub(src2.to_str().unwrap(), &db).unwrap();
        books::do_update_reading_progress(&b2.id, 10, Some("epubcfi(/6/2)"), &db).unwrap();
        let vw = vocab::do_add_vocab_word(&b1.id, "ephemeral", "brief", None, None, None, &db)
            .unwrap();

        let tok = bind_destination(
            &db,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();

        // 2. Stage & upload G2 editing ONLY Book 2's title + reading progress and
        //    reviewing Vocab word V once (NO lifecycle rows in G2's staged revisions!).
        books::do_update_book(&b2.id, Some("Book Two Updated"), None, None, None, &db).unwrap();
        books::do_update_reading_progress(&b2.id, 40, Some("epubcfi(/6/8)"), &db).unwrap();
        vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
        let cyc2 = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(
            cyc2,
            PublishCycleOutcome::StagedPendingConfirmation { generation: 2, .. }
        ));

        // 3. G2 confirms remotely BEFORE local observation; meanwhile user deletes
        //    BOTH Vocab word V AND Book 2 locally!
        provider.confirm_all_staged().unwrap();
        vocab::do_remove_vocab_word(&vw.id, &db).unwrap();
        books::do_delete_book(&b2.id, &db).unwrap();

        let w1 = load_local_state(&db).unwrap().writer_id;
        checkpoint_and_drop(db);
        (b1.id, b2.id, vw.id, w1)
    };

    // 4. Simulate backup restore (remove `.sync-install-token`) -> rotates W1 -> W2.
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
    let cyc_after = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
        .unwrap();
    assert!(matches!(
        cyc_after,
        PublishCycleOutcome::StagedPendingConfirmation {
            writer_id,
            generation: 1,
            ..
        } if writer_id == w2
    ));
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();
    assert!(list_dirty_revisions(&db2).unwrap().is_empty());

    // BOTH SQLite projection AND reconstructed remote view MUST keep Book 2 AND Vocab V DELETED!
    let local_proj = load_replica_state(&db2).unwrap().project();
    assert!(local_proj.books.contains_key(&book1_id));
    assert!(
        !local_proj.books.contains_key(&book2_id),
        "Book 2 must remain deleted locally after restore reconciliation"
    );
    assert!(
        !local_proj.vocab_words.contains_key(&vw_id),
        "Vocab word V must remain deleted locally after restore reconciliation"
    );

    let (remote_view, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    let remote_proj = remote_view.project();
    assert!(remote_proj.books.contains_key(&book1_id));
    assert!(
        !remote_proj.books.contains_key(&book2_id),
        "Book 2 must not resurrect in remote view after restore reconciliation"
    );
    assert!(
        !remote_proj.vocab_words.contains_key(&vw_id),
        "Vocab word V must not resurrect in remote view after restore reconciliation"
    );

    // 5. Also verify post-restore deletion: edit Book 1 title in W2/G2, confirm remotely,
    //    restore (W2 -> W3), delete Book 1 under W3 BEFORE publish_cycle -> stays deleted!
    books::do_update_book(&book1_id, Some("Book One Updated"), None, None, None, &db2).unwrap();
    publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    checkpoint_and_drop(db2);

    fs::remove_file(install_token_path(dir.path())).unwrap();
    let db3 = Db::init(dir.path()).unwrap();
    let w3 = load_local_state(&db3).unwrap().writer_id;
    assert_ne!(w3, w2);
    books::do_delete_book(&book1_id, &db3).unwrap();

    let tok3 = bind_destination(
        &db3,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    publish_cycle(&db3, &tok3, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db3, &tok3, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();

    assert!(!load_replica_state(&db3).unwrap().project().books.contains_key(&book1_id));
    let (remote_final, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert!(!remote_final.project().books.contains_key(&book1_id));
}

#[test]
fn r2_finding_2_one_review_across_all_three_orderings_newer_review_crash_and_progress() {
    // -------------------------------------------------------------------------
    // Ordering 2a-i: Staged review STILL pending on provider -> restore ->
    // fails closed (preserving staged identity & offline reading/edits) ->
    // newer unsent review under W2 -> crash/reopen -> still fails closed ->
    // exact confirmation arrives -> safe progress with exact total 2 (W1:1, W2:1)!
    // -------------------------------------------------------------------------
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-r2f2a1", "lib-r2f2a1");
        let mut provider = SimulatedProvider::new();

        let (book_id, vw_id, w1, g2_manifest_key) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("r2f2a1.epub");
            write_fixture_epub(&src, "Ordering 2a", "Author", "r2f2a1-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "pending", "awaiting", None, None, None, &db)
                .unwrap();

            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            // Review 1 under W1, stage & upload W1/G2, leave Staged (NOT confirmed!).
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            let PublishCycleOutcome::StagedPendingConfirmation {
                writer_id: w1,
                generation: 2,
                manifest_key,
                ..
            } = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap()
            else {
                panic!("expected W1/G2 StagedPendingConfirmation");
            };
            checkpoint_and_drop(db);
            (book.id, vw.id, w1, manifest_key)
        };

        // Simulate restore (remove install token) while W1/G2 is STILL Staged!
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

        // Both publish_cycle and observe_and_confirm_staged MUST fail closed!
        let err_pub = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap_err();
        assert!(matches!(
            err_pub,
            DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ref object_key,
            } if writer_id == w1 && object_key == &g2_manifest_key.as_str()
        ));
        let err_obs = observe_and_confirm_staged(
            &db2,
            &tok2,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err_obs,
            DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ..
            } if writer_id == w1
        ));

        // Original staged identity & rows MUST remain preserved intact.
        let preserved = load_staged_generation_summary(&db2, &dest).unwrap().unwrap();
        assert_eq!(preserved.writer_id, w1);
        assert_eq!(preserved.generation, 2);

        // Offline reading (live DB read + page turn) AND normal local edits
        // (including a newer unsent review!) MUST keep working!
        let live_title: String = db2
            .reader()
            .query_row(
                "SELECT title FROM books WHERE id = ?1",
                params![book_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live_title, "Ordering 2a");
        books::do_update_reading_progress(&book_id, 25, Some("epubcfi(/6/4)"), &db2).unwrap();
        vocab::do_update_vocab_mastery(&vw_id, "mastered", None, &db2).unwrap();
        assert_eq!(load_replica_state(&db2).unwrap().vocab_words[&vw_id].reviews.total(), 2);

        // Simulate crash / reopen (install token intact, writer stays W2).
        checkpoint_and_drop(db2);
        let db3 = Db::init(dir.path()).unwrap();
        assert_eq!(load_local_state(&db3).unwrap().writer_id, w2);
        let tok3 = bind_destination(
            &db3,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        // Still fails closed while W1/G2 remains Staged remotely!
        assert!(matches!(
            publish_cycle(&db3, &tok3, PublicationRuntimeMode::OfflineSimulator, &mut provider),
            Err(DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ..
            }) if writer_id == w1
        ));

        // Now exact remote confirmation arrives for W1/G2!
        provider.confirm_all_staged().unwrap();

        // Next publish_cycle credits W1/G2 ONCE and stages W2/G1 for the newer unsent review!
        let cyc_w2 = publish_cycle(&db3, &tok3, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(
            cyc_w2,
            PublishCycleOutcome::StagedPendingConfirmation {
                writer_id,
                generation: 1,
                ..
            } if writer_id == w2
        ));
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db3, &tok3, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();
        assert!(list_dirty_revisions(&db3).unwrap().is_empty());

        let local = load_replica_state(&db3).unwrap();
        assert_eq!(local.vocab_words[&vw_id].reviews.total(), 2);
        assert_eq!(local.vocab_words[&vw_id].reviews.writer_increments.get(&w1), Some(&1));
        assert_eq!(local.vocab_words[&vw_id].reviews.writer_increments.get(&w2), Some(&1));

        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote.vocab_words[&vw_id].reviews.total(), 2);
        assert_eq!(remote.vocab_words[&vw_id].reviews.writer_increments.get(&w1), Some(&1));
        assert_eq!(remote.vocab_words[&vw_id].reviews.writer_increments.get(&w2), Some(&1));
    }

    // -------------------------------------------------------------------------
    // Ordering 2a-ii: Same pending-stage restore with ZERO newer reviews ->
    // fails closed while staged, then when exact confirmation arrives ->
    // UpToDate with exact total 1 (W1:1)!
    // -------------------------------------------------------------------------
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-r2f2a2", "lib-r2f2a2");
        let mut provider = SimulatedProvider::new();

        let (vw_id, w1) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("r2f2a2.epub");
            write_fixture_epub(&src, "Ordering 2a Solo", "Author", "r2f2a2-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "solo", "single", None, None, None, &db)
                .unwrap();
            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            let w1 = load_local_state(&db).unwrap().writer_id;
            checkpoint_and_drop(db);
            (vw.id, w1)
        };

        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        assert!(matches!(
            publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider),
            Err(DurablePublishError::PriorStagePendingResolution { writer_id, generation: 2, .. })
                if writer_id == w1
        ));

        provider.confirm_all_staged().unwrap();
        let cyc = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(cyc, PublishCycleOutcome::UpToDate { .. }));
        assert!(list_dirty_revisions(&db2).unwrap().is_empty());
        assert_eq!(load_replica_state(&db2).unwrap().vocab_words[&vw_id].reviews.total(), 1);
        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote.vocab_words[&vw_id].reviews.total(), 1);
    }

    // -------------------------------------------------------------------------
    // Ordering 2b: Confirmed remotely -> restore -> observe_and_confirm_staged
    // AND deliver_confirmation_callback called BEFORE publish_cycle ->
    // credits W1/G2 once without double-counting!
    // -------------------------------------------------------------------------
    {
        // 2b-i: direct observe_and_confirm_staged before publish_cycle (0 newer reviews -> total 1).
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-r2f2b1", "lib-r2f2b1");
        let mut provider = SimulatedProvider::new();

        let (vw_id, w1) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("r2f2b1.epub");
            write_fixture_epub(&src, "Ordering 2b Observe", "Author", "r2f2b1-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "observe", "watch", None, None, None, &db)
                .unwrap();
            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            let w1 = load_local_state(&db).unwrap().writer_id;
            checkpoint_and_drop(db);
            (vw.id, w1)
        };

        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        assert_ne!(load_local_state(&db2).unwrap().writer_id, w1);
        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        let obs = observe_and_confirm_staged(
            &db2,
            &tok2,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        assert!(matches!(
            obs,
            ConfirmOutcome::Confirmed {
                writer_id,
                generation: 2,
                retained_newer_revisions: 0,
                ..
            } if writer_id == w1
        ));
        assert!(list_dirty_revisions(&db2).unwrap().is_empty());
        assert!(matches!(
            publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap(),
            PublishCycleOutcome::UpToDate { .. }
        ));
        assert_eq!(load_replica_state(&db2).unwrap().vocab_words[&vw_id].reviews.total(), 1);
        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote.vocab_words[&vw_id].reviews.total(), 1);
    }

    {
        // 2b-ii: deliver_confirmation_callback before publish_cycle (+1 newer unsent review -> total 2).
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-r2f2b2", "lib-r2f2b2");
        let mut provider = SimulatedProvider::new();

        let (vw_id, w1, manifest_key) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("r2f2b2.epub");
            write_fixture_epub(&src, "Ordering 2b Callback", "Author", "r2f2b2-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "callback", "notify", None, None, None, &db)
                .unwrap();
            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            let PublishCycleOutcome::StagedPendingConfirmation {
                writer_id: w1,
                generation: 2,
                manifest_key,
                ..
            } = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap()
            else {
                panic!("expected W1/G2");
            };
            provider.confirm_all_staged().unwrap();
            checkpoint_and_drop(db);
            (vw.id, w1, manifest_key)
        };

        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        let w2 = load_local_state(&db2).unwrap().writer_id;
        assert_ne!(w2, w1);
        vocab::do_update_vocab_mastery(&vw_id, "mastered", None, &db2).unwrap();

        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        let cb = ConfirmationCallback {
            token: tok2.clone(),
            observed_account_id: dest.account_id.clone(),
            writer_id: w1,
            generation: 2,
            object_key: manifest_key,
        };
        let obs = deliver_confirmation_callback(
            &db2,
            &cb,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap();
        assert!(matches!(
            obs,
            ConfirmOutcome::Confirmed {
                writer_id,
                generation: 2,
                retained_newer_revisions,
                ..
            } if writer_id == w1 && retained_newer_revisions >= 1
        ));

        publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();
        assert!(list_dirty_revisions(&db2).unwrap().is_empty());

        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote.vocab_words[&vw_id].reviews.total(), 2);
        assert_eq!(remote.vocab_words[&vw_id].reviews.writer_increments.get(&w1), Some(&1));
        assert_eq!(remote.vocab_words[&vw_id].reviews.writer_increments.get(&w2), Some(&1));
    }

    // -------------------------------------------------------------------------
    // Ordering 2c: W1/G2 confirmed remotely -> peer relays W1/G2 ->
    // merge_verified_remote_peer called BEFORE local observation ->
    // credits own W1/G2 first, no false fork rotation, exact total 1 (and 2
    // with a newer unsent review); plus out-of-order partial-blob relay fails
    // closed until exact confirmation completes!
    // -------------------------------------------------------------------------
    {
        let dir_a = TempDir::new().unwrap();
        let dir_peer = TempDir::new().unwrap();
        let dest = test_dest("acct-r2f2c", "lib-r2f2c");
        let mut provider = SimulatedProvider::new();

        let db_a = Db::init(dir_a.path()).unwrap();
        capture_initial_library(&db_a).unwrap();
        let src = dir_a.path().join("r2f2c.epub");
        write_fixture_epub(&src, "Ordering 2c Relay", "Author", "r2f2c-body", false);
        let book = books::do_import_epub(src.to_str().unwrap(), &db_a).unwrap();
        let vw = vocab::do_add_vocab_word(&book.id, "relay", "forward", None, None, None, &db_a)
            .unwrap();

        let tok_a = bind_destination(
            &db_a,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();
        let w1 = load_local_state(&db_a).unwrap().writer_id;

        // Device A adds 1 review and uploads W1/G2; provider confirms W1/G2,
        // Device A does NOT observe yet!
        vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db_a).unwrap();
        publish_cycle(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();

        // Separate peer merges W1/G2 and publishes W_peer/G1 relaying {W1: 1}!
        let db_peer = Db::init(dir_peer.path()).unwrap();
        capture_initial_library(&db_peer).unwrap();
        let tok_peer = bind_destination(
            &db_peer,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        merge_verified_remote_peer(
            &db_peer,
            &tok_peer,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            w1,
        )
        .unwrap();
        let peer_writer = load_local_state(&db_peer).unwrap().writer_id;
        publish_cycle(&db_peer, &tok_peer, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(
            &db_peer,
            &tok_peer,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();

        // Device A calls merge_verified_remote_peer BEFORE local observation!
        merge_verified_remote_peer(
            &db_a,
            &tok_a,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            peer_writer,
        )
        .unwrap();
        assert_eq!(
            load_local_state(&db_a).unwrap().writer_id,
            w1,
            "peer relaying our own confirmed stage must not trigger false fork rotation"
        );
        assert!(list_dirty_revisions(&db_a).unwrap().is_empty());
        assert!(matches!(
            publish_cycle(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap(),
            PublishCycleOutcome::UpToDate { .. }
        ));
        assert_eq!(load_replica_state(&db_a).unwrap().vocab_words[&vw.id].reviews.total(), 1);
        let (remote1, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote1.vocab_words[&vw.id].reviews.total(), 1);

        // Now also verify partial-confirmation relay on W1/G3 (import Book 2 + 1 review):
        // confirm manifest & chunks while leaving Book 2's blob Staged, peer relays W1/G3 ->
        // Device A fails closed with PriorStagePendingResolution, then once blob confirms,
        // Device A merges cleanly with writer == W1 and exact total == 2!
        let src2 = dir_a.path().join("r2f2c_b2.epub");
        write_fixture_epub(&src2, "Partial Blob Relay", "Author", "r2f2c-b2", false);
        let book2 = books::do_import_epub(src2.to_str().unwrap(), &db_a).unwrap();
        let b2_digest = Sha256Digest::parse_canonical(
            &load_replica_state(&db_a).unwrap().books[&book2.id].file_ref.digest,
        )
        .unwrap();
        let b2_blob_key = ObjectKey::blob(dest.library_id.clone(), b2_digest);
        vocab::do_update_vocab_mastery(&vw.id, "mastered", None, &db_a).unwrap();
        publish_cycle(&db_a, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();

        // Confirm everything in W1/G3 EXCEPT Book 2's blob!
        for k in provider.pending_staged_keys() {
            if k != b2_blob_key {
                provider.confirm_key(&k).unwrap();
            }
        }
        // Peer also holds the same EPUB bytes locally, merges W1/G3 (whose
        // metadata + chunks are confirmed), and publishes W_peer/G2 while
        // Book 2's shared blob remains Staged!
        let src2_peer = dir_peer.path().join("r2f2c_b2_peer.epub");
        fs::copy(&src2, &src2_peer).unwrap();
        books::do_import_epub(src2_peer.to_str().unwrap(), &db_peer).unwrap();
        merge_verified_remote_peer(
            &db_peer,
            &tok_peer,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            w1,
        )
        .unwrap();
        collections::do_create_collection("Peer Note", &db_peer).unwrap();
        publish_cycle(&db_peer, &tok_peer, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        // Confirm ONLY W_peer/G2 chunks & manifest (keep Book 2's blob Staged!).
        for k in provider.pending_staged_keys() {
            if k != b2_blob_key {
                provider.confirm_key(&k).unwrap();
            }
        }

        // Device A MUST fail closed rather than rotating & double-counting!
        assert!(matches!(
            merge_verified_remote_peer(
                &db_a,
                &tok_a,
                PublicationRuntimeMode::OfflineSimulator,
                &provider,
                peer_writer,
            ),
            Err(DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 3,
                ..
            }) if writer_id == w1
        ));
        assert_eq!(load_local_state(&db_a).unwrap().writer_id, w1);

        // Once Book 2's blob finishes confirming, Device A merges cleanly with exact total 2!
        provider.confirm_key(&b2_blob_key).unwrap();
        merge_verified_remote_peer(
            &db_a,
            &tok_a,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            peer_writer,
        )
        .unwrap();
        assert_eq!(load_local_state(&db_a).unwrap().writer_id, w1);
        assert!(list_dirty_revisions(&db_a).unwrap().is_empty());
        assert_eq!(load_replica_state(&db_a).unwrap().vocab_words[&vw.id].reviews.total(), 2);
        let (remote2, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(remote2.vocab_words[&vw.id].reviews.total(), 2);
    }
}

#[test]
fn r2_finding_3_manifest_first_confirmed_with_failed_blob_and_deleted_book_supersedes() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("r2f3.epub");
    write_fixture_epub(&src, "Manifest First Delete", "Author", "r2f3-body", true);
    let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
    let blob_digest = Sha256Digest::parse_canonical(
        &load_replica_state(&db).unwrap().books[&book.id].file_ref.digest,
    )
    .unwrap();

    let dest = test_dest("acct-r2f3", "lib-r2f3");
    let tok = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    // Stage everything for G1 (blobs, chunks, manifest all Staged).
    let PublishCycleOutcome::StagedPendingConfirmation {
        generation: 1,
        manifest_key: g1_manifest_key,
        ..
    } = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap()
    else {
        panic!("expected G1 StagedPendingConfirmation");
    };

    // Out-of-order provider arrival: confirm G1's MANIFEST first, while the
    // book blob FAILS remotely!
    let blob_key = ObjectKey::blob(dest.library_id.clone(), blob_digest);
    provider.confirm_key(&g1_manifest_key).unwrap();
    provider.fail_staged(&blob_key, "blob upload failed").unwrap();

    // Delete the book and its local file!
    books::do_delete_book(&book.id, &db).unwrap();
    assert!(!db.resolve_path(&book.file_path).exists());

    // Next publish_cycle MUST abandon G1 (NEVER retrying the deleted blob!) and
    // supersede it with G2 carrying the deletion tombstone!
    provider.clear_ops();
    let cyc2 = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
        .unwrap();
    match cyc2 {
        PublishCycleOutcome::StagedPendingConfirmation {
            generation: 2,
            abandoned_generations,
            pinned_blob_reads: 0,
            ..
        } => {
            assert_eq!(abandoned_generations, vec![1]);
        }
        other => panic!("expected G2 superseding manifest-first G1, got {other:?}"),
    }
    assert!(
        !provider.newly_staged_keys().contains(&blob_key),
        "must NEVER retry uploading bytes of deleted unpublished book"
    );

    provider.confirm_all_staged().unwrap();
    let conf2 = observe_and_confirm_staged(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
        None,
    )
    .unwrap();
    assert!(matches!(conf2, ConfirmOutcome::Confirmed { generation: 2, .. }));

    let (reconstructed, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
    assert!(reconstructed.books.contains_key(&book.id));
    assert!(
        !reconstructed.project().books.contains_key(&book.id),
        "deleted book must not reconstruct as live after G2 supersedes G1"
    );

    // Subsequent compatibility/fork check must treat our own abandoned G1 cleanly!
    let check = check_remote_compatibility_and_forks(
        &db,
        &tok,
        PublicationRuntimeMode::OfflineSimulator,
        &provider,
    )
    .unwrap();
    assert_eq!(check.rotated_from, None);
    assert_eq!(check.fork_reason, None);
}

#[test]
fn r2_finding_5_inconsistent_high_last_allocated_generation_fails_closed_in_o1() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src = dir.path().join("r2f5.epub");
    write_fixture_epub(&src, "Bounded Check", "Author", "r2f5-body", false);
    books::do_import_epub(src.to_str().unwrap(), &db).unwrap();

    let dest = test_dest("acct-r2f5", "lib-r2f5");
    let tok = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    let mut provider = SimulatedProvider::new();

    publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
        .unwrap();

    // Tamper last_allocated_generation to huge/inconsistent values
    // (must fail closed immediately in O(1), never looping 1..=last_allocated_generation!).
    for bad_gen in [i64::MAX, i64::MAX - 1, 1_000_000_000, 100] {
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE sync_destination_writers SET last_allocated_generation = ?1",
                params![bad_gen],
            )
            .unwrap();
        }
        let err = check_remote_compatibility_and_forks(
            &db,
            &tok,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap_err();
        assert!(
            matches!(err, DurablePublishError::CorruptState(_)),
            "expected CorruptState for inconsistent last_allocated_generation={bad_gen}, got {err:?}"
        );
    }
    // Negative values are also rejected at the SQLite CHECK constraint boundary.
    {
        let conn = db.conn.lock().unwrap();
        assert!(conn
            .execute(
                "UPDATE sync_destination_writers SET last_allocated_generation = -5",
                [],
            )
            .is_err());
    }
}

#[test]
fn r3_finding_1_direct_fork_with_unobserved_confirmed_stage_credits_once() {
    // Run BOTH subcases:
    // - extra_review_on_b = false -> exact local & remote total == 1 (W1: 1)
    // - extra_review_on_b = true  -> exact local & remote total == 2 (W1: 1, W2: 1)
    for extra_review_on_b in [false, true] {
        let dir_a = TempDir::new().unwrap();
        let dir_b = TempDir::new().unwrap();
        let tag = if extra_review_on_b { "extra" } else { "exact" };
        let dest = test_dest(&format!("acct-r3f1-{tag}"), &format!("lib-r3f1-{tag}"));
        let mut provider = SimulatedProvider::new();

        // 1. Confirm G1, review once, send G2 and confirm remotely WITHOUT observing.
        let (book_id, vw_id, w1) = {
            let db = Db::init(dir_a.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir_a.path().join("r3f1.epub");
            write_fixture_epub(&src, "Original Title", "Author", "r3f1-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "direct", "straight", None, None, None, &db)
                .unwrap();
            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            let PublishCycleOutcome::StagedPendingConfirmation {
                generation: 2,
                ..
            } = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap()
            else {
                panic!("expected G2 StagedPendingConfirmation");
            };
            provider.confirm_all_staged().unwrap();
            let w1 = load_local_state(&db).unwrap().writer_id;
            checkpoint_and_drop(db);
            (book.id, vw.id, w1)
        };

        // 2. Clone the staged DB WITH the install token (A and B both have W1 + staged G2!).
        copy_dir_recursive(dir_a.path(), dir_b.path(), true);

        // 3. A observes G2 and publishes a title-only G3.
        {
            let db_a = Db::init(dir_a.path()).unwrap();
            let tok_a = bind_destination(
                &db_a,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            observe_and_confirm_staged(
                &db_a,
                &tok_a,
                PublicationRuntimeMode::OfflineSimulator,
                &provider,
                None,
            )
            .unwrap();
            books::do_update_book(&book_id, Some("Clone A G3 Title"), None, None, None, &db_a)
                .unwrap();
            let cyc_a3 = publish_cycle(
                &db_a,
                &tok_a,
                PublicationRuntimeMode::OfflineSimulator,
                &mut provider,
            )
            .unwrap();
            assert!(matches!(
                cyc_a3,
                PublishCycleOutcome::StagedPendingConfirmation { generation: 3, .. }
            ));
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(
                &db_a,
                &tok_a,
                PublicationRuntimeMode::OfflineSimulator,
                &provider,
                None,
            )
            .unwrap();
        }

        // 4. B (optionally adds 1 newer unsent review) calls publish_cycle:
        //    MUST credit exact confirmed G2 ONCE BEFORE rotating for G3!
        let db_b = Db::init(dir_b.path()).unwrap();
        let tok_b = bind_destination(
            &db_b,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        if extra_review_on_b {
            vocab::do_update_vocab_mastery(&vw_id, "mastered", None, &db_b).unwrap();
        }

        let cyc_b = publish_cycle(
            &db_b,
            &tok_b,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
        )
        .unwrap();
        assert!(matches!(
            cyc_b,
            PublishCycleOutcome::StagedPendingConfirmation { .. }
                | PublishCycleOutcome::UpToDate { .. }
        ));
        provider.confirm_all_staged().unwrap();
        let _ = observe_and_confirm_staged(
            &db_b,
            &tok_b,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            None,
        )
        .unwrap();
        assert!(list_dirty_revisions(&db_b).unwrap().is_empty());

        let w2 = load_local_state(&db_b).unwrap().writer_id;
        assert_ne!(w2, w1);

        let expected_total = if extra_review_on_b { 2 } else { 1 };
        let local_b = load_replica_state(&db_b).unwrap();
        assert_eq!(
            local_b.vocab_words[&vw_id].reviews.total(),
            expected_total,
            "local review total mismatch for extra_review_on_b={extra_review_on_b}"
        );
        assert_eq!(
            local_b.books[&book_id].title.grouped_values()[0].value,
            "Clone A G3 Title"
        );
        assert_eq!(
            local_b.vocab_words[&vw_id].reviews.writer_increments.get(&w1),
            Some(&1)
        );
        if extra_review_on_b {
            assert_eq!(
                local_b.vocab_words[&vw_id].reviews.writer_increments.get(&w2),
                Some(&1)
            );
        } else {
            assert!(
                !local_b.vocab_words[&vw_id]
                    .reviews
                    .writer_increments
                    .contains_key(&w2)
            );
        }

        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert_eq!(
            remote.vocab_words[&vw_id].reviews.total(),
            expected_total,
            "reconstructed remote review total mismatch for extra_review_on_b={extra_review_on_b}"
        );
        assert_eq!(
            remote.books[&book_id].title.grouped_values()[0].value,
            "Clone A G3 Title"
        );
    }
}

#[test]
fn r3_finding_2_invalidated_import_manifest_first_restore_blocks_without_resurrection_or_double_count()
{
    // Subcase A: manifest & chunks of G2 confirmed, Book Y blob failed, Book Y
    // deleted, local-only G3 staged, then restore (W1 -> W2) + publish_cycle ->
    // MUST fail closed BEFORE dropping G3 or mutating local_replica (Y stays
    // deleted, review count stays 1, Y bytes never retried)!
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-r3f2a", "lib-r3f2a");
        let mut provider = SimulatedProvider::new();

        let (book_a_id, book_y_id, vw_id, w1, g2_manifest_key, y_blob_key) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src_a = dir.path().join("r3f2a_a.epub");
            write_fixture_epub(&src_a, "Book A", "Author", "r3f2a-a", false);
            let book_a = books::do_import_epub(src_a.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book_a.id, "anchor", "stay", None, None, None, &db)
                .unwrap();

            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            // G2 adds Book Y + 1 review of A's vocab word!
            let src_y = dir.path().join("r3f2a_y.epub");
            write_fixture_epub(&src_y, "Book Y Ephemeral", "Author", "r3f2a-y", true);
            let book_y = books::do_import_epub(src_y.to_str().unwrap(), &db).unwrap();
            let y_digest = Sha256Digest::parse_canonical(
                &load_replica_state(&db).unwrap().books[&book_y.id].file_ref.digest,
            )
            .unwrap();
            let y_blob_key = ObjectKey::blob(dest.library_id.clone(), y_digest);
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();

            let PublishCycleOutcome::StagedPendingConfirmation {
                writer_id: w1,
                generation: 2,
                manifest_key: g2_manifest_key,
                ..
            } = publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap()
            else {
                panic!("expected G2 StagedPendingConfirmation");
            };

            // Confirm G2's manifest and chunks, FAIL Book Y's blob!
            provider.fail_staged(&y_blob_key, "blob failed").unwrap();
            for k in provider.pending_staged_keys() {
                provider.confirm_key(&k).unwrap();
            }

            // Delete Book Y and its local file, then replace G2 with local-only G3!
            books::do_delete_book(&book_y.id, &db).unwrap();
            assert!(!db.resolve_path(&book_y.file_path).exists());
            let StageLocalOutcome::StagedNew {
                summary: g3_sum,
                abandoned_invalidated_generation: Some(2),
                ..
            } = stage_or_resume_local(
                &db,
                &tok,
                PublicationRuntimeMode::OfflineSimulator,
                &provider,
            )
            .unwrap()
            else {
                panic!("expected local-only G3 replacing abandoned G2");
            };
            assert_eq!(g3_sum.generation, 3);
            checkpoint_and_drop(db);
            (book_a.id, book_y.id, vw.id, w1, g2_manifest_key, y_blob_key)
        };

        // Close, remove `.sync-install-token`, reopen (W1 -> W2), call publish_cycle!
        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        assert_ne!(load_local_state(&db2).unwrap().writer_id, w1);
        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        provider.clear_ops();
        let err = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap_err();
        assert!(matches!(
            err,
            DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ref object_key,
            } if writer_id == w1 && object_key == &g2_manifest_key.as_str()
        ));

        // Direct observe_and_confirm_staged also blocks cleanly without dropping G3!
        assert!(matches!(
            observe_and_confirm_staged(
                &db2,
                &tok2,
                PublicationRuntimeMode::OfflineSimulator,
                &provider,
                None,
            ),
            Err(DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ..
            }) if writer_id == w1
        ));

        // Superseding G3 evidence preserved, local replica UNMUTATED, Y stays deleted,
        // review count stays 1, Y bytes NEVER retried, offline reads/edits work!
        let staged_kept = load_staged_generation_summary(&db2, &dest).unwrap().unwrap();
        assert_eq!(staged_kept.writer_id, w1);
        assert_eq!(staged_kept.generation, 3);
        assert!(
            !provider.newly_staged_keys().contains(&y_blob_key),
            "must never retry deleted Book Y bytes"
        );
        assert!(provider.newly_staged_keys().is_empty());

        let local_state = load_replica_state(&db2).unwrap();
        let local_proj = local_state.project();
        assert!(local_proj.books.contains_key(&book_a_id));
        assert!(
            !local_proj.books.contains_key(&book_y_id),
            "Book Y must NOT revive locally"
        );
        assert_eq!(
            local_state.vocab_words[&vw_id].reviews.total(),
            1,
            "Word review total must stay 1 locally"
        );

        // Offline reading & normal local edits stay available!
        books::do_update_reading_progress(&book_a_id, 50, Some("epubcfi(/6/6)"), &db2).unwrap();
    }

    // Subcase B: Same abandoned G2 (manifest confirmed, Y blob failed) where G2
    // was abandoned by upload_staged_to_provider BEFORE G3 was ever staged, then
    // restore -> prior_writers check ALSO fails closed without merging G2!
    {
        let dir = TempDir::new().unwrap();
        let dest = test_dest("acct-r3f2b", "lib-r3f2b");
        let mut provider = SimulatedProvider::new();

        let (book_y_id, vw_id, w1) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src_a = dir.path().join("r3f2b_a.epub");
            write_fixture_epub(&src_a, "Book A2", "Author", "r3f2b-a", false);
            let book_a = books::do_import_epub(src_a.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book_a.id, "safe", "guard", None, None, None, &db)
                .unwrap();

            let tok = bind_destination(
                &db,
                dest.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            let src_y = dir.path().join("r3f2b_y.epub");
            write_fixture_epub(&src_y, "Book Y2", "Author", "r3f2b-y", false);
            let book_y = books::do_import_epub(src_y.to_str().unwrap(), &db).unwrap();
            let y_digest = Sha256Digest::parse_canonical(
                &load_replica_state(&db).unwrap().books[&book_y.id].file_ref.digest,
            )
            .unwrap();
            let y_blob_key = ObjectKey::blob(dest.library_id.clone(), y_digest);
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();

            publish_cycle(&db, &tok, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.fail_staged(&y_blob_key, "blob failed").unwrap();
            for k in provider.pending_staged_keys() {
                provider.confirm_key(&k).unwrap();
            }
            books::do_delete_book(&book_y.id, &db).unwrap();
            let up = upload_staged_to_provider(
                &db,
                &tok,
                PublicationRuntimeMode::OfflineSimulator,
                &mut provider,
            )
            .unwrap();
            assert!(matches!(
                up,
                UploadOutcome::AbandonedInvalidated {
                    abandoned_generation: 2
                }
            ));
            assert!(load_staged_generation_summary(&db, &dest).unwrap().is_none());
            let w1 = load_local_state(&db).unwrap().writer_id;
            checkpoint_and_drop(db);
            (book_y.id, vw.id, w1)
        };

        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        let tok2 = bind_destination(
            &db2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        let err = publish_cycle(&db2, &tok2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap_err();
        assert!(matches!(
            err,
            DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ..
            } if writer_id == w1
        ));
        let local = load_replica_state(&db2).unwrap();
        assert!(!local.project().books.contains_key(&book_y_id));
        assert_eq!(local.vocab_words[&vw_id].reviews.total(), 1);
    }

    // Subcase C (no token restore): Peer 2 with identical Book Y bytes under
    // another ID merges abandoned W1/G2 and publishes a confirmed full view
    // while W1 holds local-only superseding G3. Calling merge_verified_remote_peer
    // on W1 MUST block unsafe rotation (preserving G3, keeping Y deleted, count 1,
    // same writer W1), allowing W1 to publish & confirm G3 and then cleanly retry
    // the peer merge with Y still deleted, count 1, and same writer W1!
    {
        let dir_1 = TempDir::new().unwrap();
        let dir_2 = TempDir::new().unwrap();
        let dest = test_dest("acct-r3f2c", "lib-r3f2c");
        let mut provider = SimulatedProvider::new();

        let db_1 = Db::init(dir_1.path()).unwrap();
        capture_initial_library(&db_1).unwrap();
        let src_a = dir_1.path().join("r3f2c_a.epub");
        write_fixture_epub(&src_a, "Book A3", "Author", "r3f2c-a", false);
        let book_a = books::do_import_epub(src_a.to_str().unwrap(), &db_1).unwrap();
        let vw = vocab::do_add_vocab_word(&book_a.id, "peer", "relay", None, None, None, &db_1)
            .unwrap();

        let tok_1 = bind_destination(
            &db_1,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        publish_cycle(&db_1, &tok_1, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db_1, &tok_1, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();
        let w1 = load_local_state(&db_1).unwrap().writer_id;

        // G2 adds Book Y + 1 review of A's word; confirm G2 metadata, fail Y's blob!
        let src_y = dir_1.path().join("r3f2c_y.epub");
        write_fixture_epub(&src_y, "Book Y3", "Author", "r3f2c-y", false);
        let book_y = books::do_import_epub(src_y.to_str().unwrap(), &db_1).unwrap();
        let y_digest = Sha256Digest::parse_canonical(
            &load_replica_state(&db_1).unwrap().books[&book_y.id].file_ref.digest,
        )
        .unwrap();
        let y_blob_key = ObjectKey::blob(dest.library_id.clone(), y_digest);
        vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db_1).unwrap();

        let PublishCycleOutcome::StagedPendingConfirmation {
            generation: 2,
            manifest_key: g2_manifest_key,
            ..
        } = publish_cycle(&db_1, &tok_1, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap()
        else {
            panic!("expected G2");
        };
        provider.fail_staged(&y_blob_key, "blob failed").unwrap();
        for k in provider.pending_staged_keys() {
            provider.confirm_key(&k).unwrap();
        }

        // Delete Y and stage local-only superseding G3 on W1!
        books::do_delete_book(&book_y.id, &db_1).unwrap();
        let StageLocalOutcome::StagedNew {
            summary: g3_sum,
            abandoned_invalidated_generation: Some(2),
            ..
        } = stage_or_resume_local(
            &db_1,
            &tok_1,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
        )
        .unwrap()
        else {
            panic!("expected local-only G3");
        };
        assert_eq!(g3_sum.generation, 3);

        // Peer 2 holds identical Y bytes under another book ID, merges W1/G2,
        // and publishes a confirmed full view (confirming the shared Y blob too!).
        let db_2 = Db::init(dir_2.path()).unwrap();
        capture_initial_library(&db_2).unwrap();
        let src_y2 = dir_2.path().join("r3f2c_y_peer.epub");
        fs::copy(&src_y, &src_y2).unwrap();
        let peer_y = books::do_import_epub(src_y2.to_str().unwrap(), &db_2).unwrap();
        assert_ne!(peer_y.id, book_y.id);
        let tok_2 = bind_destination(
            &db_2,
            dest.clone(),
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();
        merge_verified_remote_peer(
            &db_2,
            &tok_2,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            w1,
        )
        .unwrap();
        let peer_writer = load_local_state(&db_2).unwrap().writer_id;
        publish_cycle(&db_2, &tok_2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db_2, &tok_2, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();

        // Calling merge_verified_remote_peer on W1 BEFORE G3 uploads MUST block
        // unsafe rotation without dropping G3, reviving book_y, or doubling count!
        let err = merge_verified_remote_peer(
            &db_1,
            &tok_1,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            peer_writer,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DurablePublishError::PriorStagePendingResolution {
                writer_id,
                generation: 2,
                ref object_key,
            } if writer_id == w1 && object_key == &g2_manifest_key.as_str()
        ));
        assert_eq!(load_local_state(&db_1).unwrap().writer_id, w1);
        assert_eq!(
            load_staged_generation_summary(&db_1, &dest).unwrap().unwrap().generation,
            3
        );
        let mid = load_replica_state(&db_1).unwrap();
        assert!(!mid.project().books.contains_key(&book_y.id));
        assert_eq!(mid.vocab_words[&vw.id].reviews.total(), 1);

        // W1 can still publish & confirm intact G3, then retry the peer merge
        // cleanly: original book_y stays deleted, count stays 1, writer stays W1!
        let cyc3 = publish_cycle(&db_1, &tok_1, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(
            cyc3,
            PublishCycleOutcome::StagedPendingConfirmation {
                writer_id,
                generation: 3,
                ..
            } if writer_id == w1
        ));
        provider.confirm_all_staged().unwrap();
        observe_and_confirm_staged(&db_1, &tok_1, PublicationRuntimeMode::OfflineSimulator, &provider, None)
            .unwrap();

        merge_verified_remote_peer(
            &db_1,
            &tok_1,
            PublicationRuntimeMode::OfflineSimulator,
            &provider,
            peer_writer,
        )
        .unwrap();
        assert_eq!(load_local_state(&db_1).unwrap().writer_id, w1);
        assert!(list_dirty_revisions(&db_1).unwrap().is_empty());
        let after = load_replica_state(&db_1).unwrap();
        assert!(
            !after.project().books.contains_key(&book_y.id),
            "original deleted Book Y must stay deleted locally after peer merge"
        );
        assert!(after.project().books.contains_key(&peer_y.id));
        assert_eq!(after.vocab_words[&vw.id].reviews.total(), 1);

        let (remote, _) = reconstruct_library_view(&provider, &dest.library_id).unwrap();
        assert!(!remote.project().books.contains_key(&book_y.id));
        assert!(remote.project().books.contains_key(&peer_y.id));
        assert_eq!(remote.vocab_words[&vw.id].reviews.total(), 1);
    }
}

#[test]
fn r3_finding_3_paused_submitted_stage_cannot_be_discarded_without_provider_resolution() {
    // Run BOTH timing subcases from review:
    // - confirm_before_pause = true  (G2 confirms before pausing -> restore -> resume -> total 1)
    // - confirm_before_pause = false (G2 confirms AFTER resume -> blocks while staged -> total 1)
    for confirm_before_pause in [true, false] {
        let dir = TempDir::new().unwrap();
        let tag = if confirm_before_pause { "pre" } else { "post" };
        let dest_a = test_dest(&format!("acct-r3f3a-{tag}"), &format!("lib-r3f3a-{tag}"));
        let dest_b = test_dest(&format!("acct-r3f3b-{tag}"), &format!("lib-r3f3b-{tag}"));
        let mut provider = SimulatedProvider::new();

        let (vw_id, w1, g2_key) = {
            let db = Db::init(dir.path()).unwrap();
            capture_initial_library(&db).unwrap();
            let src = dir.path().join("r3f3.epub");
            write_fixture_epub(&src, "Paused Discard Guard", "Author", "r3f3-body", false);
            let book = books::do_import_epub(src.to_str().unwrap(), &db).unwrap();
            let vw = vocab::do_add_vocab_word(&book.id, "paused", "held", None, None, None, &db)
                .unwrap();

            let tok_a = bind_destination(
                &db,
                dest_a.clone(),
                ProtectionMode::UnencryptedTestDraft,
                PublicationRuntimeMode::OfflineSimulator,
            )
            .unwrap();
            publish_cycle(&db, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap();
            provider.confirm_all_staged().unwrap();
            observe_and_confirm_staged(&db, &tok_a, PublicationRuntimeMode::OfflineSimulator, &provider, None)
                .unwrap();

            // Send 1 review in G2.
            vocab::do_update_vocab_mastery(&vw.id, "learning", None, &db).unwrap();
            let PublishCycleOutcome::StagedPendingConfirmation {
                writer_id: w1,
                generation: 2,
                manifest_key,
                ..
            } = publish_cycle(&db, &tok_a, PublicationRuntimeMode::OfflineSimulator, &mut provider)
                .unwrap()
            else {
                panic!("expected G2 StagedPendingConfirmation");
            };

            if confirm_before_pause {
                provider.confirm_all_staged().unwrap();
            }

            // Pause for changed account!
            handle_account_change(&db, "simulator", Some(&dest_b.account_id)).unwrap();

            // Attempting to discard the potentially submitted paused stage MUST FAIL CLOSED!
            let discard_err = abandon_paused_staged_generation(&db, &dest_a).unwrap_err();
            assert!(matches!(
                discard_err,
                DurablePublishError::PriorStagePendingResolution {
                    writer_id,
                    generation: 2,
                    ref object_key,
                } if writer_id == w1 && object_key == &manifest_key.as_str()
            ));

            // Staged rows & switching guard MUST remain intact!
            assert!(load_staged_generation_summary(&db, &dest_a).unwrap().is_some());
            assert!(matches!(
                bind_destination(
                    &db,
                    dest_b.clone(),
                    ProtectionMode::UnencryptedTestDraft,
                    PublicationRuntimeMode::OfflineSimulator,
                ),
                Err(DurablePublishError::OtherDestinationHasUnresolvedStage { .. })
            ));

            checkpoint_and_drop(db);
            (vw.id, w1, manifest_key)
        };

        // Close, remove `.sync-install-token`, reopen (W1 -> W2), resume original account!
        fs::remove_file(install_token_path(dir.path())).unwrap();
        let db2 = Db::init(dir.path()).unwrap();
        assert_ne!(load_local_state(&db2).unwrap().writer_id, w1);

        let tok_a2 = resume_destination_if_account_matches(
            &db2,
            &dest_a,
            &dest_a.account_id,
            PublicationRuntimeMode::OfflineSimulator,
        )
        .unwrap();

        if !confirm_before_pause {
            // Still Staged remotely -> MUST fail closed until exact confirmation arrives!
            assert!(matches!(
                publish_cycle(&db2, &tok_a2, PublicationRuntimeMode::OfflineSimulator, &mut provider),
                Err(DurablePublishError::PriorStagePendingResolution {
                    writer_id,
                    generation: 2,
                    ref object_key,
                }) if writer_id == w1 && object_key == &g2_key.as_str()
            ));
            provider.confirm_all_staged().unwrap();
        }

        // Exact confirmation present -> credits G2 ONCE and reaches UpToDate with exact total 1!
        let cyc = publish_cycle(&db2, &tok_a2, PublicationRuntimeMode::OfflineSimulator, &mut provider)
            .unwrap();
        assert!(matches!(cyc, PublishCycleOutcome::UpToDate { .. }));
        assert!(list_dirty_revisions(&db2).unwrap().is_empty());
        assert_eq!(load_replica_state(&db2).unwrap().vocab_words[&vw_id].reviews.total(), 1);
        let (remote, _) = reconstruct_library_view(&provider, &dest_a.library_id).unwrap();
        assert_eq!(remote.vocab_words[&vw_id].reviews.total(), 1);
    }
}

#[test]
fn stale_token_cannot_disconnect_newer_paused_session_across_pause_resume_pause() {
    use super::{disconnect_paused_destination, pause_binding_for_account_change};

    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let dest = test_dest("acct-stale-paused", "lib-stale-paused");
    // Session 1: bind at epoch N.
    let tok_n = bind_destination(
        &db,
        dest.clone(),
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Active);

    // Pause session 1 -> epoch N + 1.
    assert!(pause_binding_for_account_change(&db, &tok_n, Some("acct-other")).unwrap());
    let paused_n1 = load_destination(&db, &dest).unwrap().unwrap();
    assert_eq!(paused_n1.status, DestinationStatus::PausedAccountMismatch);
    assert_eq!(paused_n1.binding_epoch, tok_n.binding_epoch + 1);

    // Resume same key -> epoch N + 2 (Active).
    let tok_n2 = resume_destination_if_account_matches(
        &db,
        &dest,
        &dest.account_id,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .unwrap();
    assert_eq!(tok_n2.binding_epoch, tok_n.binding_epoch + 2);

    // Pause session 2 -> epoch N + 3.
    assert!(pause_binding_for_account_change(&db, &tok_n2, Some("acct-other-2")).unwrap());
    let paused_n3 = load_destination(&db, &dest).unwrap().unwrap();
    assert_eq!(paused_n3.status, DestinationStatus::PausedAccountMismatch);
    assert_eq!(paused_n3.binding_epoch, tok_n.binding_epoch + 3);
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Active);

    // Stale token from epoch N MUST NOT disconnect the newer paused session at N + 3!
    assert!(matches!(
        disconnect_paused_destination(&db, &tok_n),
        Err(DurablePublishError::StaleBinding { .. })
    ));
    let still_paused = load_destination(&db, &dest).unwrap().unwrap();
    assert_eq!(still_paused.status, DestinationStatus::PausedAccountMismatch);
    assert_eq!(still_paused.binding_epoch, paused_n3.binding_epoch);
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Active);

    // Matching session 2 token (epoch N + 2 -> paused at N + 3) DOES disconnect cleanly!
    disconnect_paused_destination(&db, &tok_n2).unwrap();
    let disconnected = load_destination(&db, &dest).unwrap().unwrap();
    assert_eq!(disconnected.status, DestinationStatus::Disconnected);
    assert!(!disconnected.is_active);
    assert_eq!(disconnected.binding_epoch, paused_n3.binding_epoch + 1);
    assert_eq!(
        load_local_state(&db).unwrap().capture_state,
        CaptureState::Disconnected
    );

    // Already-disconnected row remains idempotent for both tokens.
    disconnect_paused_destination(&db, &tok_n2).unwrap();
    disconnect_paused_destination(&db, &tok_n).unwrap();
}
