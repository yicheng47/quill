//! Comprehensive M3a integration tests for SQLite local history capture,
//! migration 015 upgrades, writer identity rotation, initial capture with
//! interleaved edits, transactional rollback, concurrent connections, domain
//! writes + no-ops + cascades, and excluded writers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Barrier};

use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::commands::{bookmarks, books, chats, collections, vocab};
use crate::db::Db;
use crate::error::AppError;
use crate::host::{boot, BootConfig, ShellHost};
use crate::sync::blob::{book_media_type, content_ref_from_file, cover_ref_from_bytes};
use crate::sync::capture::{
    begin_initial_capture, capture_initial_book, capture_initial_library, finish_initial_capture,
    list_dirty_revisions, load_replica_state, mark_revisions_published_up_to, set_connected,
    set_disconnected, with_synced_tx,
};
use crate::sync::device::DeviceIdentity;
use crate::sync::identity::{
    install_token_path, load_local_state, read_install_token, rotate_writer_identity, CaptureState,
};
use crate::sync::merge::{
    AuthoringPair, BookFormat, EntityRef, LifecycleState, ReadingPosition, ReadingStatus, Replica,
    SurvivalCause, SyncDomain, VocabMastery,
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

/// Write a valid minimal EPUB with an embedded PNG cover image so `do_import_epub`
/// exercises both file hashing and cover BLOB extraction + hashing.
fn write_fixture_epub(path: &Path, title: &str, author: &str, with_cover: bool) {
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
    <dc:identifier id="uid">urn:uuid:fixture-{title}</dc:identifier>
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
    let ch1 = b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Hello world</p></body></html>";
    let ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap><navPoint id="n1" playOrder="1"><navLabel><text>Ch 1</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap>
</ncx>"#;
    // Valid 1x1 PNG bytes.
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
        ("OEBPS/ch1.xhtml", ch1),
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
    let count = entries.len() as u16;
    buf.extend_from_slice(&central);
    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&central_size.to_le_bytes());
    buf.extend_from_slice(&central_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());

    fs::write(path, &buf).unwrap();
}

fn write_fixture_pdf(path: &Path, title: &str) {
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![0.2.into(), 0.4.into(), 0.8.into()]),
            Operation::new("re", vec![100.into(), 100.into(), 200.into(), 300.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {},
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    let info_id = doc.add_object(dictionary! {
        "Title" => Object::string_literal(title),
        "Author" => Object::string_literal("PDF Author"),
    });
    doc.trailer.set("Root", catalog_id);
    doc.trailer.set("Info", info_id);
    doc.save(path).unwrap();
}

struct NoopHost;
impl ShellHost for NoopHost {
    fn emit(&self, _event: &str, _payload: serde_json::Value) {}
    fn emit_to(&self, _window: &str, _event: &str, _payload: serde_json::Value) {}
    fn open_url(&self, _url: &str) -> crate::error::AppResult<()> {
        Ok(())
    }
    fn reveal_path(&self, _path: &Path) -> crate::error::AppResult<()> {
        Ok(())
    }
}

/// Assert that visible SQLite rows match `load_replica_state(&db)?.project()`
/// across every synced domain with zero unresolved children.
fn assert_visible_matches_projection(db: &Db) {
    let state = load_replica_state(db).expect("load_replica_state");
    state.validate().expect("replica state valid");
    let proj = state.project();
    assert!(
        proj.unresolved_children.is_empty(),
        "unexpected unresolved children: {:?}",
        proj.unresolved_children
    );

    let conn = db.reader();

    struct DbBookRow {
        title: String,
        author: String,
        desc: Option<String>,
        genre: Option<String>,
        fmt: String,
        status: String,
        progress: i32,
        cfi: Option<String>,
    }

    // Books + reading states
    let mut stmt = conn
        .prepare("SELECT id, title, author, description, genre, format, status, progress, current_cfi FROM books")
        .unwrap();
    let db_books: BTreeMap<String, DbBookRow> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                DbBookRow {
                    title: r.get(1)?,
                    author: r.get(2)?,
                    desc: r.get(3)?,
                    genre: r.get(4)?,
                    fmt: r.get(5)?,
                    status: r.get(6)?,
                    progress: r.get(7)?,
                    cfi: r.get(8)?,
                },
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    assert_eq!(proj.books.len(), db_books.len(), "books count mismatch");
    for (id, row) in &db_books {
        let pb = proj.books.get(id).expect("projected book exists");
        assert_eq!(pb.title.as_deref(), Some(row.title.as_str()));
        assert_eq!(pb.author.as_deref(), Some(row.author.as_str()));
        assert_eq!(pb.description.as_deref(), row.desc.as_deref());
        assert_eq!(pb.genre.as_deref(), row.genre.as_deref());
        assert_eq!(pb.format.as_str(), row.fmt.as_str());

        let prs = proj
            .reading_states
            .get(id)
            .and_then(|r| r.projected.as_ref())
            .expect("projected reading state exists");
        assert_eq!(prs.status.as_str(), row.status.as_str());
        assert_eq!(i32::from(prs.progress), row.progress);
        assert_eq!(prs.locator.as_deref(), row.cfi.as_deref());
    }

    // Highlights
    let mut stmt = conn
        .prepare("SELECT id, color, note FROM highlights")
        .unwrap();
    let db_hls: BTreeMap<String, (String, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(proj.highlights.len(), db_hls.len(), "highlights count mismatch");
    for (id, (color, note)) in &db_hls {
        let ph = proj.highlights.get(id).expect("projected highlight");
        assert_eq!(ph.color.as_deref(), Some(color.as_str()));
        assert_eq!(ph.note.as_deref(), note.as_deref());
    }

    // Bookmarks
    let mut stmt = conn
        .prepare("SELECT id, book_id, cfi, label FROM bookmarks")
        .unwrap();
    let db_bms: BTreeMap<String, (String, String, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(proj.bookmarks.len(), db_bms.len(), "bookmarks count mismatch");
    for (id, (book_id, cfi, label)) in &db_bms {
        let pb = proj.bookmarks.get(id).expect("projected bookmark");
        assert_eq!(pb.book_id, *book_id);
        assert_eq!(pb.cfi, *cfi);
        assert_eq!(pb.label.as_deref(), label.as_deref());
    }

    struct DbVocabRow {
        book_id: String,
        word: String,
        mastery: String,
        review_count: i64,
        next_review_at: Option<i64>,
        cfi: Option<String>,
    }

    // Vocab words
    let mut stmt = conn
        .prepare("SELECT id, book_id, word, mastery, review_count, next_review_at, cfi FROM vocab_words")
        .unwrap();
    let db_vocab: BTreeMap<String, DbVocabRow> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                DbVocabRow {
                    book_id: r.get(1)?,
                    word: r.get(2)?,
                    mastery: r.get(3)?,
                    review_count: r.get(4)?,
                    next_review_at: r.get(5)?,
                    cfi: r.get(6)?,
                },
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(proj.vocab_words.len(), db_vocab.len(), "vocab count mismatch");
    for (id, row) in &db_vocab {
        let pv = proj.vocab_words.get(id).expect("projected vocab");
        assert_eq!(pv.book_id, row.book_id);
        assert_eq!(pv.word, row.word);
        assert_eq!(pv.mastery.as_str(), row.mastery.as_str());
        assert_eq!(pv.review_count as i64, row.review_count);
        assert_eq!(pv.next_review_at, row.next_review_at);
        assert_eq!(pv.cfi.as_deref(), row.cfi.as_deref());
    }

    // Collections & memberships
    let mut stmt = conn
        .prepare("SELECT id, name, sort_order FROM collections")
        .unwrap();
    let db_cols: BTreeMap<String, (String, i32)> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(proj.collections.len(), db_cols.len(), "collections count mismatch");
    for (id, (name, sort_order)) in &db_cols {
        let pc = proj.collections.get(id).expect("projected collection");
        assert_eq!(pc.name.as_deref(), Some(name.as_str()));
        assert_eq!(pc.sort_order, *sort_order);
    }

    let mut stmt = conn
        .prepare("SELECT collection_id, book_id FROM collection_books")
        .unwrap();
    let db_members: BTreeSet<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let proj_members: BTreeSet<(String, String)> = proj
        .collection_memberships
        .iter()
        .map(|m| (m.collection_id.clone(), m.book_id.clone()))
        .collect();
    assert_eq!(proj_members, db_members, "memberships mismatch");

    // Chats & messages
    let mut stmt = conn.prepare("SELECT id, book_id, title, pinned FROM chats").unwrap();
    let db_chats: BTreeMap<String, (String, String, bool)> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0))))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(proj.chats.len(), db_chats.len(), "chats count mismatch");
    for (id, (book_id, title, pinned)) in &db_chats {
        let pc = proj.chats.get(id).expect("projected chat");
        assert_eq!(pc.book_id, *book_id);
        assert_eq!(pc.title.as_deref(), Some(title.as_str()));
        assert_eq!(pc.pinned, *pinned);
    }

    let mut stmt = conn
        .prepare("SELECT id, chat_id, role, content FROM chat_messages")
        .unwrap();
    let db_msgs: BTreeMap<String, (String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(proj.chat_messages.len(), db_msgs.len(), "chat_messages count mismatch");
    for (id, (chat_id, role, content)) in &db_msgs {
        let pm = proj.chat_messages.get(id).expect("projected chat_message");
        assert_eq!(pm.chat_id, *chat_id);
        assert_eq!(pm.role, *role);
        assert_eq!(pm.content, *content);
    }
}

#[test]
fn populated_v14_upgrade_preserves_data_legacy_tables_device_json_and_idempotent_restart() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("books")).unwrap();
    fs::create_dir_all(dir.path().join("covers")).unwrap();

    // Seed device.json ahead of upgrade.
    let device_before = DeviceIdentity::load_or_create(dir.path()).unwrap();

    // Build a populated v14 database with legacy sync rows intact.
    {
        let conn = Connection::open(dir.path().join("quill.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=OFF;")
            .unwrap();
        Db::run_migrations_up_to(&conn, 14).unwrap();

        let ts: i64 = 1_700_000_000_000;
        conn.execute(
            "INSERT INTO books (id, title, author, description, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
             VALUES ('b1', 'Frankenstein', 'Mary Shelley', 'Classic', 'books/b1.epub', 'epub', 'Gothic', 220, 'reading', 35, 'epubcfi(/6/8)', ?1, ?1, 'legacy-dev', ?2)",
            params![ts, b"\x89PNGcover".as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('h1', 'b1', 'epubcfi(/6/8!/2)', 'yellow', 'Keep me', 'Quote', ?1, ?1, 'legacy-dev')",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _replay_state (peer_device, last_event_id, last_snapshot_id, updated_at)
             VALUES ('peer-1', 'ev-9', 'snap-2', ?1)",
            params![ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _tombstones (entity, id, ts) VALUES ('book', 'dead-book', ?1)",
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

    // Upgrade through desktop Db::init.
    let db1 = Db::init(dir.path()).unwrap();
    assert_eq!(db1.schema_version(), 18);

    // device.json untouched and separate from replica writer_id.
    let device_after = DeviceIdentity::load_or_create(dir.path()).unwrap();
    assert_eq!(device_after, device_before);

    let state1 = load_local_state(&db1).unwrap();
    assert_eq!(state1.capture_state, CaptureState::Inactive);
    assert_eq!(state1.counter, 0);
    assert_eq!(state1.writer_generation, 1);
    assert_ne!(state1.writer_id.to_string(), device_after.device_uuid);
    assert_eq!(
        read_install_token(dir.path()).as_deref(),
        Some(state1.install_token.as_str())
    );
    #[cfg(target_os = "macos")]
    assert!(
        crate::sync::identity::is_excluded_from_backup(&install_token_path(dir.path())),
        "installation token must carry macOS backup exclusion xattr"
    );

    // Existing rows & legacy sync tables are preserved intact.
    {
        let conn = db1.reader();
        let (title, updated_by): (String, String) = conn
            .query_row(
                "SELECT title, updated_by_device FROM books WHERE id = 'b1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "Frankenstein");
        assert_eq!(updated_by, "legacy-dev");

        let replay_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM _replay_state", [], |r| r.get(0))
            .unwrap();
        let tomb_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM _tombstones", [], |r| r.get(0))
            .unwrap();
        let outbox_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM _pending_publish", [], |r| r.get(0))
            .unwrap();
        assert_eq!((replay_cnt, tomb_cnt, outbox_cnt), (1, 1, 1));
    }

    // Never-linked local edits stay local (zero sync rows / dirty revisions).
    let col = collections::do_create_collection("Local Only", &db1).unwrap();
    books::do_update_book("b1", Some("Frankenstein Revised"), None, None, None, &db1).unwrap();
    bookmarks::do_add_bookmark("b1", "epubcfi(/6/10)", Some("Ch 2"), &db1).unwrap();
    collections::do_add_book_to_collection(&col.id, "b1", &db1).unwrap();
    assert_eq!(load_local_state(&db1).unwrap().counter, 0);
    assert!(list_dirty_revisions(&db1).unwrap().is_empty());
    assert!(load_replica_state(&db1).unwrap().books.is_empty());

    // Idempotent restart preserves writer identity, token, and data.
    drop(db1);
    let db2 = Db::init(dir.path()).unwrap();
    let state2 = load_local_state(&db2).unwrap();
    assert_eq!(state2.writer_id, state1.writer_id);
    assert_eq!(state2.install_token, state1.install_token);
    assert_eq!(state2.writer_generation, 1);
    assert_eq!(state2.capture_state, CaptureState::Inactive);
}

#[test]
fn pre_upgrade_v14_db_keeps_mcp_readonly_and_rejects_writes_without_partial_writes() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("books")).unwrap();
    let db_path = dir.path().join("quill.db");

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        Db::run_migrations_up_to(&conn, 14).unwrap();
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at)
             VALUES ('c1', 'Pre-Upgrade', 0, 1000, 1000)",
            [],
        )
        .unwrap();
    }

    // Read-only open works cleanly on v14 without creating token or mutating schema.
    let ro = Db::open_readonly(&db_path).unwrap();
    let cols = collections::query_collections(&ro).unwrap();
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0].name, "Pre-Upgrade");
    assert!(!install_token_path(dir.path()).exists());
    assert_eq!(ro.schema_version(), 14);
    drop(ro);

    // Read-write open (MCP) does not migrate and rejects writes BEFORE any file copy or SQL write.
    let rw = Db::open_readwrite(&db_path).unwrap();
    assert_eq!(rw.schema_version(), 14);

    let src_epub = dir.path().join("incoming.epub");
    write_fixture_epub(&src_epub, "Blocked Book", "Author", false);

    assert!(books::do_import_epub(src_epub.to_str().unwrap(), &rw).is_err());
    assert!(collections::do_create_collection("Blocked Col", &rw).is_err());

    // Zero stray copied books, zero new collection rows, no install token, schema still v14.
    let book_files: Vec<_> = fs::read_dir(dir.path().join("books")).unwrap().collect();
    assert!(book_files.is_empty(), "pre-upgrade import left stray file");
    assert_eq!(collections::query_collections(&rw).unwrap().len(), 1);
    assert!(!install_token_path(dir.path()).exists());
    assert_eq!(rw.schema_version(), 14);
}

#[test]
fn failed_transaction_rolls_back_visible_rows_and_sync_history_atomically() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let src_epub = dir.path().join("book.epub");
    write_fixture_epub(&src_epub, "Original", "Author", false);
    let book = books::do_import_epub(src_epub.to_str().unwrap(), &db).unwrap();

    let state_before = load_local_state(&db).unwrap();
    let dirty_before = list_dirty_revisions(&db).unwrap();

    // 1. Failing command (invalid status passed alongside valid title change) leaves no partial edit.
    let err = books::do_update_book(
        &book.id,
        Some("Should Roll Back"),
        None,
        None,
        Some("not-a-status"),
        &db,
    );
    assert!(err.is_err());
    assert_eq!(books::query_book(&db, &book.id).unwrap().title, "Original");
    assert_eq!(load_local_state(&db).unwrap().counter, state_before.counter);
    assert_eq!(list_dirty_revisions(&db).unwrap(), dirty_before);

    // 2. Explicit mid-transaction failure after both SQL write and sync capture rolls back everything.
    let tx_err: Result<(), AppError> = with_synced_tx(&db, |tx, ctx| {
        tx.execute(
            "UPDATE books SET title = 'Half Written' WHERE id = ?1",
            params![book.id],
        )?;
        ctx.record_book_title(tx, &book.id, "Half Written".into())?;
        Err(AppError::Other("simulated crash mid-tx".into()))
    });
    assert!(tx_err.is_err());
    assert_eq!(books::query_book(&db, &book.id).unwrap().title, "Original");
    assert_eq!(load_local_state(&db).unwrap().counter, state_before.counter);
    assert_eq!(
        load_local_state(&db).unwrap().revision_seq,
        state_before.revision_seq
    );
    assert_eq!(list_dirty_revisions(&db).unwrap(), dirty_before);
    assert_visible_matches_projection(&db);
}

#[test]
fn all_domain_writes_noops_batch_edits_last_page_turn_cascades_and_exclusions() {
    let dir = TempDir::new().unwrap();
    let core = boot(
        BootConfig {
            app_data_base_dir: dir.path().join("appdata"),
            log_dir: dir.path().join("logs"),
            is_dev: true,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: None,
        },
        Arc::new(NoopHost),
    )
    .unwrap();
    let db = &core.db;

    capture_initial_library(db).unwrap();

    // Import EPUB (with cover) and PDF (with rendered cover).
    let epub_src = dir.path().join("dune.epub");
    let pdf_src = dir.path().join("spec.pdf");
    write_fixture_epub(&epub_src, "Dune", "Frank Herbert", true);
    write_fixture_pdf(&pdf_src, "Sync Spec");

    let epub_book = books::do_import_epub(epub_src.to_str().unwrap(), db).unwrap();
    let pdf_book = books::do_import_pdf(pdf_src.to_str().unwrap(), db).unwrap();

    // Verify sync_books carries content refs and ZERO local paths or derived page counts.
    {
        let conn = db.reader();
        let raw_json: String = conn
            .query_row(
                "SELECT record_json FROM sync_books WHERE id = ?1",
                params![epub_book.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw_json.contains("file_path"));
        assert!(!raw_json.contains("cover_path"));
        assert!(!raw_json.contains("pages"));
    }

    let rep = load_replica_state(db).unwrap();
    assert_eq!(rep.books[&epub_book.id].format, BookFormat::Epub);
    assert!(rep.books[&epub_book.id].cover_ref.is_some());
    assert_eq!(rep.books[&pdf_book.id].format, BookFormat::Pdf);
    assert!(rep.books[&pdf_book.id].cover_ref.is_some());
    assert_visible_matches_projection(db);

    // Metadata updates + no-op checks.
    books::do_update_book(
        &epub_book.id,
        Some("Dune (1965)"),
        Some("Frank Herbert"), // unchanged -> no-op
        Some("Sci-Fi"),
        None,
        db,
    )
    .unwrap();
    let after_meta = load_local_state(db).unwrap();
    books::do_update_book(
        &epub_book.id,
        Some("Dune (1965)"),
        Some("Frank Herbert"),
        Some("Sci-Fi"),
        None,
        db,
    )
    .unwrap();
    assert_eq!(
        load_local_state(db).unwrap().counter,
        after_meta.counter,
        "identical metadata update must be a no-op"
    );

    // Reading state: relocate, no-op repeat, mark_finished preserving locator,
    // reopen-finished at saved locator no-op, MCP status="finished" sets 100%,
    // mark unread preserves position, and rapid page turns ending on final position.
    books::do_update_reading_progress(&epub_book.id, 42, Some("epubcfi(/6/14)"), db).unwrap();
    let c_after_reloc = load_local_state(db).unwrap().counter;
    books::do_update_reading_progress(&epub_book.id, 42, Some("epubcfi(/6/14)"), db).unwrap();
    assert_eq!(
        load_local_state(db).unwrap().counter,
        c_after_reloc,
        "unchanged relocate must create no revision"
    );

    books::do_mark_finished(&epub_book.id, db).unwrap();
    let c_after_fin = load_local_state(db).unwrap().counter;
    assert_eq!(c_after_fin, c_after_reloc + 1);
    let b_fin = books::query_book(db, &epub_book.id).unwrap();
    assert_eq!(b_fin.status, "finished");
    assert_eq!(b_fin.progress, 100);
    assert_eq!(b_fin.current_cfi.as_deref(), Some("epubcfi(/6/14)"));

    // Repeat mark_finished and initial layout callback on finished book are no-ops.
    books::do_mark_finished(&epub_book.id, db).unwrap();
    books::do_update_reading_progress(&epub_book.id, 42, Some("epubcfi(/6/14)"), db).unwrap();
    assert_eq!(load_local_state(db).unwrap().counter, c_after_fin);
    assert_eq!(books::query_book(db, &epub_book.id).unwrap().progress, 100);

    // MCP/status="finished" on PDF also sets 100% and preserves PDF v1 locator.
    books::do_update_reading_progress(&pdf_book.id, 30, Some("pdf:v1:p12"), db).unwrap();
    books::do_update_book(&pdf_book.id, None, None, None, Some("finished"), db).unwrap();
    let pdf_fin = books::query_book(db, &pdf_book.id).unwrap();
    assert_eq!(pdf_fin.status, "finished");
    assert_eq!(pdf_fin.progress, 100);
    assert_eq!(pdf_fin.current_cfi.as_deref(), Some("pdf:v1:p12"));

    // Mark unread preserves progress and locator.
    books::do_update_book(&pdf_book.id, None, None, None, Some("unread"), db).unwrap();
    let pdf_unread = books::query_book(db, &pdf_book.id).unwrap();
    assert_eq!(pdf_unread.status, "unread");
    assert_eq!(pdf_unread.progress, 100);
    assert_eq!(pdf_unread.current_cfi.as_deref(), Some("pdf:v1:p12"));

    // Rapid page turns coalesce incrementally to 1 dirty row per book and preserve final position.
    for page in 1..=25 {
        let cfi = format!("epubcfi(/6/{})", page * 2);
        books::do_update_reading_progress(&epub_book.id, page * 3, Some(&cfi), db).unwrap();
    }
    let dirty_rs: Vec<_> = list_dirty_revisions(db)
        .unwrap()
        .into_iter()
        .filter(|d| d.domain == SyncDomain::ReadingStates && d.entity_id == epub_book.id)
        .collect();
    assert_eq!(dirty_rs.len(), 1, "page turns must coalesce to one dirty row");

    // Highlights & bookmarks + no-ops.
    let hl1 = bookmarks::do_add_highlight(
        &epub_book.id,
        "epubcfi(/6/14!/2,/4)",
        Some("yellow"),
        Some("First note"),
        Some("Fear is the mind-killer"),
        db,
    )
    .unwrap();
    let hl2 = bookmarks::do_add_highlight(
        &epub_book.id,
        "epubcfi(/6/16!/2,/4)",
        Some("blue"),
        None,
        Some("Second quote"),
        db,
    )
    .unwrap();
    let c_hl = load_local_state(db).unwrap().counter;
    bookmarks::do_update_highlight_color(&hl1.id, "yellow", db).unwrap();
    bookmarks::do_update_highlight_note(&hl1.id, "First note", db).unwrap();
    bookmarks::do_update_highlight_note(&hl2.id, "", db).unwrap();
    assert_eq!(
        load_local_state(db).unwrap().counter,
        c_hl,
        "no-op highlight updates must create no revisions"
    );
    bookmarks::do_update_highlight_color(&hl1.id, "green", db).unwrap();
    bookmarks::do_update_highlight_note(&hl1.id, "Updated note", db).unwrap();
    bookmarks::do_remove_highlight(&hl2.id, db).unwrap();
    let c_hl_del = load_local_state(db).unwrap().counter;
    bookmarks::do_remove_highlight(&hl2.id, db).unwrap();
    assert_eq!(load_local_state(db).unwrap().counter, c_hl_del);

    let bm1 = bookmarks::do_add_bookmark(&epub_book.id, "epubcfi(/6/20)", Some("Ch 4"), db).unwrap();
    let bm2 = bookmarks::do_add_bookmark(&pdf_book.id, "pdf:v1:p40", Some("Page 40"), db).unwrap();
    bookmarks::do_remove_bookmark(&bm2.id, db).unwrap();

    // Vocabulary: dedup no-op, reviews incrementing per-writer counter, batch remove_vocab_lemma.
    let v1 = vocab::do_add_vocab_word(
        &epub_book.id,
        "gom jabbar",
        "High-handed enemy",
        Some("The gom jabbar."),
        Some("Bene Gesserit test"),
        Some("epubcfi(/6/10)"),
        db,
    )
    .unwrap();
    let c_v1 = load_local_state(db).unwrap().counter;
    let v1_dup = vocab::do_add_vocab_word(
        &epub_book.id,
        "Gom Jabbar",
        "Duplicate",
        Some("The gom jabbar."),
        None,
        Some("epubcfi(/6/10)"),
        db,
    )
    .unwrap();
    assert_eq!(v1_dup.id, v1.id);
    assert_eq!(
        load_local_state(db).unwrap().counter,
        c_v1,
        "deduped vocab add must create no revision"
    );
    vocab::do_update_vocab_mastery(&v1.id, "learning", Some(1_800_000_000_000), db).unwrap();
    vocab::do_update_vocab_mastery(&v1.id, "mastered", Some(1_900_000_000_000), db).unwrap();

    let v_batch_1 = vocab::do_add_vocab_word(
        &epub_book.id,
        "spice",
        "Melange",
        Some("Context 1"),
        None,
        Some("epubcfi(/6/12)"),
        db,
    )
    .unwrap();
    let v_batch_2 = vocab::do_add_vocab_word(
        &pdf_book.id,
        "Spice",
        "Melange",
        Some("Context 2"),
        None,
        Some("pdf:v1:p2"),
        db,
    )
    .unwrap();
    assert_eq!(vocab::do_remove_vocab_lemma("SPICE", db).unwrap(), 2);
    let rep_after_lemma = load_replica_state(db).unwrap();
    assert!(rep_after_lemma.vocab_words[&v_batch_1.id]
        .lifecycle
        .candidates()[0]
        .value
        .is_deleted());
    assert!(rep_after_lemma.vocab_words[&v_batch_2.id]
        .lifecycle
        .candidates()[0]
        .value
        .is_deleted());

    // Collections: create, rename + no-op, batch reorder (only moved ones emit),
    // batch add_books_to_collection, remove + explicit re-add, delete cascade.
    let col_a = collections::do_create_collection("Favorites", db).unwrap();
    let col_b = collections::do_create_collection("Sci-Fi", db).unwrap();
    let col_c = collections::do_create_collection("Temporary", db).unwrap();

    let c_col = load_local_state(db).unwrap().counter;
    collections::do_rename_collection(&col_a.id, "Favorites", db).unwrap();
    collections::do_reorder_collections(&[col_a.id.clone(), col_b.id.clone(), col_c.id.clone()], db)
        .unwrap();
    assert_eq!(
        load_local_state(db).unwrap().counter,
        c_col,
        "no-op rename & unchanged reorder must create no revisions"
    );
    collections::do_rename_collection(&col_a.id, "All-Time Favorites", db).unwrap();
    collections::do_reorder_collections(&[col_b.id.clone(), col_a.id.clone(), col_c.id.clone()], db)
        .unwrap();

    // Batch add with duplicates; remove and re-add supersedes removal.
    collections::do_add_books_to_collection(
        &col_a.id,
        &[epub_book.id.clone(), pdf_book.id.clone(), epub_book.id.clone()],
        db,
    )
    .unwrap();
    collections::do_add_book_to_collection(&col_c.id, &pdf_book.id, db).unwrap();
    let c_mem = load_local_state(db).unwrap().counter;
    collections::do_add_book_to_collection(&col_a.id, &epub_book.id, db).unwrap();
    assert_eq!(load_local_state(db).unwrap().counter, c_mem);

    collections::do_remove_book_from_collection(&col_a.id, &pdf_book.id, db).unwrap();
    collections::do_add_book_to_collection(&col_a.id, &pdf_book.id, db).unwrap();
    collections::do_delete_collection(&col_c.id, db).unwrap();

    // Chats & ordered messages + delete cascade.
    let chat1 = chats::do_create_chat(&epub_book.id, Some("Themes"), Some("gpt-test"), db).unwrap();
    let chat2 = chats::do_create_chat(&epub_book.id, Some("Throwaway"), None, db).unwrap();
    chats::do_rename_chat(&chat1.id, "Themes", db).unwrap(); // no-op
    chats::do_rename_chat(&chat1.id, "Dune Themes", db).unwrap();
    let m1 = chats::do_save_chat_message(&chat1.id, "user", "Explain ecology", None, None, db).unwrap();
    let m2 = chats::do_save_chat_message(&chat1.id, "assistant", "Arrakis ecology...", None, None, db)
        .unwrap();
    chats::do_save_chat_message(&chat2.id, "user", "Delete me", None, None, db).unwrap();
    chats::do_delete_chat(&chat2.id, db).unwrap();

    let rep_msgs = load_replica_state(db).unwrap();
    assert_eq!(rep_msgs.chat_messages[&m1.id].order, 1);
    assert_eq!(rep_msgs.chat_messages[&m2.id].order, 2);

    assert_visible_matches_projection(db);

    // Excluded writes must NOT allocate counters or create dirty revisions!
    let state_pre_excluded = load_local_state(db).unwrap();
    let dirty_pre_excluded = list_dirty_revisions(db).unwrap();
    books::update_book_pages(&core, epub_book.id.clone(), 999).unwrap();
    crate::commands::settings::set_setting(&core, "theme".into(), "dark".into()).unwrap();
    crate::commands::settings::set_book_settings_bulk(
        &core,
        epub_book.id.clone(),
        std::collections::HashMap::from([("font_size".into(), "22".into())]),
    )
    .unwrap();
    core.secrets.set("test_secret", "never-synced").unwrap();
    crate::commands::mcp::mcp_set_write_access(&core, true).unwrap();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO translations (id, book_id, source_text, translated_text, target_language, created_at, updated_at)
             VALUES ('tr1', ?1, 'hi', '你好', 'zh', 1000, 1000)",
            params![epub_book.id],
        )
        .unwrap();
    }
    assert_eq!(load_local_state(db).unwrap().counter, state_pre_excluded.counter);
    assert_eq!(
        load_local_state(db).unwrap().revision_seq,
        state_pre_excluded.revision_seq
    );
    assert_eq!(list_dirty_revisions(db).unwrap(), dirty_pre_excluded);

    // Verify last page turn survives restart before deleting epub_book.
    let db_path_dir = db.data_dir.clone();
    let reopened = Db::init(&db_path_dir).unwrap();
    let reopened_book = books::query_book(&reopened, &epub_book.id).unwrap();
    assert_eq!(reopened_book.status, "reading");
    assert_eq!(reopened_book.progress, 75);
    assert_eq!(reopened_book.current_cfi.as_deref(), Some("epubcfi(/6/50)"));
    let reopened_proj = load_replica_state(&reopened).unwrap().project();
    assert_eq!(
        reopened_proj.reading_states[&epub_book.id]
            .projected
            .as_ref()
            .unwrap(),
        &ReadingPosition::new(ReadingStatus::Reading, 75, Some("epubcfi(/6/50)".into())).unwrap()
    );

    // Snapshot pre-delete replica state for M2b concurrent-edit survival verification.
    let peer_base = load_replica_state(&reopened).unwrap();
    let peer_writer = crate::sync::merge::WriterId::parse("90000000-0000-4000-8000-000000000009").unwrap();
    let mut peer = Replica::new(peer_writer, 0, peer_base).unwrap();
    peer.create_highlight(
        "hl-peer-concurrent".into(),
        epub_book.id.clone(),
        "epubcfi(/6/22!/2)".into(),
        Some("Peer quote".into()),
        "pink".into(),
        Some("Added offline on peer".into()),
        Some(1_700_000_050_000),
    )
    .unwrap();

    // Delete epub_book locally — must cascade M2b deletion coverage onto book + all alive descendants.
    books::do_delete_book(&epub_book.id, &reopened).unwrap();
    assert_visible_matches_projection(&reopened);

    let after_delete = load_replica_state(&reopened).unwrap();
    assert!(after_delete.books.contains_key(&epub_book.id));
    assert!(after_delete.highlights[&hl1.id].lifecycle.candidates()[0]
        .value
        .is_deleted());
    assert!(after_delete.bookmarks[&bm1.id].lifecycle.candidates()[0]
        .value
        .is_deleted());
    assert!(after_delete.vocab_words[&v1.id].lifecycle.candidates()[0]
        .value
        .is_deleted());
    assert!(after_delete.chats[&chat1.id].lifecycle.candidates()[0]
        .value
        .is_deleted());
    assert!(after_delete.chat_messages[&m1.id].lifecycle.candidates()[0]
        .value
        .is_deleted());
    assert!(!after_delete.collection_memberships[&col_a.id][&epub_book.id].is_present());

    // Merging our local deleted state with the peer's concurrent highlight must preserve M2b survival!
    let merged = after_delete.merged(peer.state()).unwrap();
    let merged_proj = merged.project();
    let surviving_book = merged_proj
        .books
        .get(&epub_book.id)
        .expect("book must survive concurrent peer highlight");
    assert_eq!(surviving_book.title.as_deref(), Some("Dune (1965)"));
    assert!(surviving_book.cover_ref.is_some());
    let survival = surviving_book
        .survived_deletion
        .as_ref()
        .expect("survival explanation present");
    assert!(survival.causes.contains(&SurvivalCause::SurvivingDescendant {
        entity: EntityRef::Highlight {
            id: "hl-peer-concurrent".into(),
        }
    }));
}

#[test]
fn initial_capture_preserves_ids_covers_refs_and_interleaved_edits() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();

    // Populate a never-linked local library with 3 books (b1 EPUB w/ cover_data,
    // b2 EPUB w/ legacy cover_path on disk, b3 PDF to be deleted mid-capture).
    let epub1 = dir.path().join("src1.epub");
    let epub2 = dir.path().join("src2.epub");
    let pdf3 = dir.path().join("src3.pdf");
    let epub4 = dir.path().join("src4.epub");
    write_fixture_epub(&epub1, "Book One", "Author One", true);
    write_fixture_epub(&epub2, "Book Two", "Author Two", false);
    write_fixture_pdf(&pdf3, "Book Three");
    write_fixture_epub(&epub4, "Book Four (Mid-Capture)", "Author Four", true);

    let b1 = books::do_import_epub(epub1.to_str().unwrap(), &db).unwrap();
    let b2 = books::do_import_epub(epub2.to_str().unwrap(), &db).unwrap();
    let b3 = books::do_import_pdf(pdf3.to_str().unwrap(), &db).unwrap();

    // Give b2 a legacy disk cover_path with cover_data = NULL to prove legacy cover preservation.
    let legacy_cover_bytes = b"\x89PNG\r\n\x1a\nlegacy-disk-cover-bytes";
    fs::write(dir.path().join("covers").join("b2.png"), legacy_cover_bytes).unwrap();
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE books SET cover_path = 'covers/b2.png', cover_data = NULL WHERE id = ?1",
            params![b2.id],
        )
        .unwrap();
    }

    let c1 = collections::do_create_collection("Classics", &db).unwrap();
    let c2 = collections::do_create_collection("Reference", &db).unwrap();
    collections::do_add_book_to_collection(&c1.id, &b1.id, &db).unwrap();
    collections::do_add_book_to_collection(&c1.id, &b2.id, &db).unwrap();

    let h2_orig = bookmarks::do_add_highlight(
        &b2.id,
        "epubcfi(/6/4!/2)",
        Some("yellow"),
        Some("Old note"),
        Some("Passage"),
        &db,
    )
    .unwrap();
    let bm2_del = bookmarks::do_add_bookmark(&b2.id, "epubcfi(/6/6)", Some("Drop me"), &db).unwrap();
    let v2 = vocab::do_add_vocab_word(
        &b2.id,
        "ephemeral",
        "short-lived",
        Some("An ephemeral state."),
        None,
        Some("epubcfi(/6/8)"),
        &db,
    )
    .unwrap();
    vocab::do_update_vocab_mastery(&v2.id, "learning", Some(1_750_000_000_000), &db).unwrap();
    let ch2 = chats::do_create_chat(&b2.id, Some("Early Chat"), None, &db).unwrap();
    chats::do_save_chat_message(&ch2.id, "user", "First Q", None, None, &db).unwrap();

    // Phase 1: begin initial capture.
    let pending = begin_initial_capture(&db).unwrap();
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Capturing);
    assert_eq!(pending.len(), 3);

    // Capture b1 only.
    assert!(capture_initial_book(&db, &b1.id).unwrap());

    // INTERLEAVED EDITS MID-CAPTURE!
    // 1) Edit ALREADY-captured b1.
    books::do_update_book(&b1.id, Some("Book One (Edited Mid-Capture)"), None, None, None, &db)
        .unwrap();
    books::do_update_reading_progress(&b1.id, 33, Some("epubcfi(/6/12)"), &db).unwrap();
    let h1_mid = bookmarks::do_add_highlight(
        &b1.id,
        "epubcfi(/6/12!/2)",
        Some("green"),
        Some("Mid-capture note"),
        Some("Quote"),
        &db,
    )
    .unwrap();

    // 2) Edit NOT-YET-captured b2 (metadata, progress, highlight edit, new highlight,
    //    bookmark delete, vocab review, chat message, membership in new collection).
    books::do_update_book(&b2.id, Some("Book Two (Edited Mid-Capture)"), None, None, None, &db)
        .unwrap();
    books::do_update_reading_progress(&b2.id, 66, Some("epubcfi(/6/18)"), &db).unwrap();
    bookmarks::do_update_highlight_note(&h2_orig.id, "Edited before b2 captured", &db).unwrap();
    let h2_new = bookmarks::do_add_highlight(
        &b2.id,
        "epubcfi(/6/18!/4)",
        Some("pink"),
        None,
        Some("New quote"),
        &db,
    )
    .unwrap();
    bookmarks::do_remove_bookmark(&bm2_del.id, &db).unwrap();
    vocab::do_update_vocab_mastery(&v2.id, "mastered", Some(1_850_000_000_000), &db).unwrap();
    chats::do_save_chat_message(&ch2.id, "assistant", "Mid-capture A", None, None, &db).unwrap();
    let c3 = collections::do_create_collection("Added Mid-Capture", &db).unwrap();
    collections::do_add_book_to_collection(&c3.id, &b2.id, &db).unwrap();
    collections::do_reorder_collections(&[c2.id.clone(), c1.id.clone(), c3.id.clone()], &db)
        .unwrap();

    // 3) Delete NOT-YET-captured b3 mid-capture.
    books::do_delete_book(&b3.id, &db).unwrap();

    // 4) Import BRAND NEW book b4 mid-capture.
    let b4 = books::do_import_epub(epub4.to_str().unwrap(), &db).unwrap();

    // Finish remaining capture.
    assert!(capture_initial_book(&db, &b2.id).unwrap());
    assert!(
        !capture_initial_book(&db, &b3.id).unwrap(),
        "deleted book must be skipped cleanly"
    );
    let final_state = finish_initial_capture(&db).unwrap();
    assert_eq!(final_state.capture_state, CaptureState::Active);

    // Assert full parity between visible rows and ReplicaState projection.
    assert_visible_matches_projection(&db);

    let rep = load_replica_state(&db).unwrap();
    assert!(rep.books.contains_key(&b1.id));
    assert!(rep.books.contains_key(&b2.id));
    assert!(!rep.books.contains_key(&b3.id));
    assert!(rep.books.contains_key(&b4.id));

    // Verify exact file_ref and legacy cover_ref preservation.
    let expected_b2_file = content_ref_from_file(
        &db.resolve_path(&b2.file_path),
        book_media_type(BookFormat::Epub),
    )
    .unwrap();
    let expected_b2_cover = cover_ref_from_bytes(Some(legacy_cover_bytes)).unwrap();
    assert_eq!(rep.books[&b2.id].file_ref, expected_b2_file);
    assert_eq!(rep.books[&b2.id].cover_ref, expected_b2_cover);

    let proj = rep.project();
    assert_eq!(
        proj.books[&b1.id].title.as_deref(),
        Some("Book One (Edited Mid-Capture)")
    );
    assert_eq!(
        proj.books[&b2.id].title.as_deref(),
        Some("Book Two (Edited Mid-Capture)")
    );
    assert_eq!(proj.highlights[&h1_mid.id].note.as_deref(), Some("Mid-capture note"));
    assert_eq!(
        proj.highlights[&h2_orig.id].note.as_deref(),
        Some("Edited before b2 captured")
    );
    assert!(proj.highlights.contains_key(&h2_new.id));
    assert!(!proj.bookmarks.contains_key(&bm2_del.id));
    assert_eq!(proj.vocab_words[&v2.id].review_count, 2);
    assert_eq!(proj.vocab_words[&v2.id].mastery, VocabMastery::Mastered);
    assert_eq!(proj.chats[&ch2.id].message_count, 2);
    assert_eq!(proj.collection_order, vec![c2.id, c1.id, c3.id]);

    // Repeat capture_initial_library is a complete no-op.
    let counter_before = load_local_state(&db).unwrap().counter;
    capture_initial_library(&db).unwrap();
    assert_eq!(load_local_state(&db).unwrap().counter, counter_before);
}

#[test]
fn initial_capture_fails_cleanly_on_missing_book_file_without_claiming_active() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();

    let epub = dir.path().join("missing-later.epub");
    write_fixture_epub(&epub, "Vanishing Book", "Author", false);
    let book = books::do_import_epub(epub.to_str().unwrap(), &db).unwrap();
    fs::remove_file(db.resolve_path(&book.file_path)).unwrap();

    let err = capture_initial_library(&db).unwrap_err();
    assert!(err.to_string().contains("Missing local book file"));
    assert_eq!(
        load_local_state(&db).unwrap().capture_state,
        CaptureState::Capturing
    );
    assert!(load_replica_state(&db).unwrap().books.is_empty());
}

#[test]
fn restored_or_mismatched_identity_rotates_safely_preserving_unpublished_revisions_and_causal_bases() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let epub1 = dir.path().join("book1.epub");
    let epub2 = dir.path().join("book2.epub");
    write_fixture_epub(&epub1, "Dune", "Frank Herbert", true);
    write_fixture_epub(&epub2, "To Delete", "Author", false);

    let b1 = books::do_import_epub(epub1.to_str().unwrap(), &db).unwrap();
    let b2 = books::do_import_epub(epub2.to_str().unwrap(), &db).unwrap();
    books::do_update_reading_progress(&b1.id, 20, Some("epubcfi(/6/6)"), &db).unwrap();
    let hl1 = bookmarks::do_add_highlight(
        &b1.id,
        "epubcfi(/6/6!/2)",
        Some("yellow"),
        Some("Published note"),
        Some("Quote"),
        &db,
    )
    .unwrap();
    let v1 = vocab::do_add_vocab_word(
        &b1.id,
        "kwisatz",
        "shortening of the way",
        None,
        None,
        None,
        &db,
    )
    .unwrap();
    vocab::do_update_vocab_mastery(&v1.id, "learning", Some(1_700_000_100_000), &db).unwrap();

    // Simulate M3b publishing and confirming all revisions up to here.
    let published_state = load_local_state(&db).unwrap();
    let w1 = published_state.writer_id;
    let published_counter = published_state.counter;
    let published_seq = published_state.revision_seq;
    let published_replica_state = load_replica_state(&db).unwrap();
    mark_revisions_published_up_to(&db, published_seq).unwrap();
    assert!(list_dirty_revisions(&db).unwrap().is_empty());

    // Simulate the original Mac continuing to author DIFFERENT edits under W1
    // starting right after `published_counter`!
    let mut original_mac = Replica::new(w1, published_counter, published_replica_state).unwrap();
    original_mac
        .set_book_title(&b1.id, "Dune (Original Mac)".into())
        .unwrap();
    original_mac.mark_finished(&b1.id).unwrap();
    original_mac
        .set_highlight_note(&hl1.id, Some("Note on original Mac".into()))
        .unwrap();
    original_mac
        .review_vocab_word(&v1.id, VocabMastery::Mastered, Some(1_700_000_500_000))
        .unwrap();

    // Meanwhile on THIS replica, author chained offline unpublished edits + reviews + delete.
    books::do_update_book(&b1.id, Some("Dune (Offline v1)"), None, None, None, &db).unwrap();
    books::do_update_book(&b1.id, Some("Dune (Offline v2)"), None, None, None, &db).unwrap();
    books::do_update_reading_progress(&b1.id, 55, Some("epubcfi(/6/12)"), &db).unwrap();
    books::do_update_reading_progress(&b1.id, 65, Some("epubcfi(/6/14)"), &db).unwrap();
    bookmarks::do_update_highlight_note(&hl1.id, "Note on restored Mac", &db).unwrap();
    vocab::do_update_vocab_mastery(&v1.id, "learning", Some(1_700_000_200_000), &db).unwrap();
    vocab::do_update_vocab_mastery(&v1.id, "learning", Some(1_700_000_300_000), &db).unwrap();
    // Edit b2 offline then delete b2 offline so covered_fields references unpublished W1 counter!
    books::do_update_book(&b2.id, Some("To Delete (Edited Offline)"), None, None, None, &db).unwrap();
    books::do_delete_book(&b2.id, &db).unwrap();

    // Simulate Time Machine restore: delete backup-excluded `.sync-install-token` and reopen!
    fs::remove_file(install_token_path(dir.path())).unwrap();
    drop(db);

    let restored_db = Db::init(dir.path()).unwrap();
    let rotated = load_local_state(&restored_db).unwrap();
    assert_ne!(rotated.writer_id, w1, "missing install token must rotate writer_id");
    assert_eq!(rotated.writer_generation, 2);
    assert_eq!(
        read_install_token(dir.path()).as_deref(),
        Some(rotated.install_token.as_str())
    );
    #[cfg(target_os = "macos")]
    assert!(crate::sync::identity::is_excluded_from_backup(
        &install_token_path(dir.path())
    ));

    // All unpublished dirty revisions now belong to W2 and still carry W1's published causal bases.
    let dirty_after = list_dirty_revisions(&restored_db).unwrap();
    assert!(!dirty_after.is_empty());
    assert!(dirty_after.iter().all(|d| d.writer_id == rotated.writer_id));

    let restored_state = load_replica_state(&restored_db).unwrap();
    assert_visible_matches_projection(&restored_db);

    // Book b2 must stay cleanly deleted locally (no self-inflicted survival!).
    assert!(!restored_state.project().books.contains_key(&b2.id));
    assert!(restored_state
        .project()
        .suppressed_entities
        .contains(&EntityRef::Book { id: b2.id.clone() }));

    // Published revisions (e.g. b1 author) kept W1; unpublished title edit is now W2 superseding ONLY W1's published counter!
    let b1_title_cand = &restored_state.books[&b1.id].title.candidates()[0];
    assert_eq!(b1_title_cand.author.writer, rotated.writer_id);
    assert!(
        b1_title_cand.supersedes.get(&w1) <= published_counter,
        "reissued edit must not supersede unpublished W1 counters: {:?}",
        b1_title_cand.supersedes
    );
    assert!(
        b1_title_cand.supersedes.get(&w1) > 0,
        "reissued edit must retain its published W1 causal base"
    );

    // Merging the rotated replica with the unrotated original Mac MUST succeed
    // with ZERO ConflictingDuplicateAuthor errors and converge in both orders!
    let merged_ab = restored_state.merged(original_mac.state()).unwrap();
    let merged_ba = original_mac.state().merged(&restored_state).unwrap();
    assert_eq!(merged_ab, merged_ba);

    let proj = merged_ab.project();
    // Both concurrent reading states (Finished vs 65%) and competing notes survive!
    assert!(proj.reading_states[&b1.id].has_conflict);
    assert_eq!(
        proj.reading_states[&b1.id].projected.as_ref().unwrap().status,
        ReadingStatus::Finished
    );
    assert_eq!(proj.reading_states[&b1.id].alternates[0].position.progress, 65);
    assert!(proj.highlights[&hl1.id].has_note_conflict);
    assert_eq!(proj.highlights[&hl1.id].note_variants.len(), 2);
    // Vocab reviews: 1 published + 1 on original Mac + 2 on restored Mac = 4 total!
    assert_eq!(proj.vocab_words[&v1.id].review_count, 4);
    // b2 remains deleted after merge!
    assert!(!proj.books.contains_key(&b2.id));

    // Mismatched token (e.g. copied onto another install with a different token) triggers a second lossless rotation!
    let w2 = rotated.writer_id;
    fs::write(
        install_token_path(dir.path()),
        format!("{}\n", uuid::Uuid::new_v4()),
    )
    .unwrap();
    books::do_update_book(&b1.id, Some("Dune (Post-Second-Rotate)"), None, None, None, &restored_db)
        .unwrap();
    let rotated2 = load_local_state(&restored_db).unwrap();
    assert_ne!(rotated2.writer_id, w2);
    assert_ne!(rotated2.writer_id, w1);
    assert_eq!(rotated2.writer_generation, 3);

    // Even after double rotation before publishing, merging with original_mac still converges cleanly!
    let state_after_rot2 = load_replica_state(&restored_db).unwrap();
    let merged2 = state_after_rot2.merged(original_mac.state()).unwrap();
    assert_eq!(merged2.project().vocab_words[&v1.id].review_count, 4);

    // Missing sync_local_state row also recovers safely via rotation.
    {
        let conn = restored_db.conn.lock().unwrap();
        conn.execute("DELETE FROM sync_local_state", []).unwrap();
    }
    let recovered = rotate_writer_identity(&restored_db).unwrap();
    assert_ne!(recovered.writer_id, rotated2.writer_id);
    assert_visible_matches_projection(&restored_db);
}

#[test]
fn disconnected_library_continues_recording_edits_and_deletes_across_restart() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let epub = dir.path().join("offline.epub");
    write_fixture_epub(&epub, "Offline Book", "Author", false);
    let book = books::do_import_epub(epub.to_str().unwrap(), &db).unwrap();
    let col = collections::do_create_collection("Offline Col", &db).unwrap();
    collections::do_add_book_to_collection(&col.id, &book.id, &db).unwrap();

    // Clear prior dirty revisions to simulate a clean published baseline, then disconnect.
    let seq = load_local_state(&db).unwrap().revision_seq;
    mark_revisions_published_up_to(&db, seq).unwrap();
    let disc_state = set_disconnected(&db).unwrap();
    assert_eq!(disc_state.capture_state, CaptureState::Disconnected);

    // Delete the book while disconnected and create a new collection.
    books::do_delete_book(&book.id, &db).unwrap();
    let col2 = collections::do_create_collection("Created While Disconnected", &db).unwrap();
    drop(db);

    // Restart and verify disconnected state, deletion marker, and dirty revisions survive.
    let reopened = Db::init(dir.path()).unwrap();
    let state = load_local_state(&reopened).unwrap();
    assert_eq!(state.capture_state, CaptureState::Disconnected);
    assert_eq!(state.writer_id, disc_state.writer_id);
    assert_visible_matches_projection(&reopened);

    let rep = load_replica_state(&reopened).unwrap();
    assert!(matches!(
        rep.books[&book.id].lifecycle.candidates()[0].value,
        LifecycleState::Deleted { .. }
    ));
    assert!(!rep.collection_memberships[&col.id][&book.id].is_present());
    assert!(rep.collections.contains_key(&col2.id));

    let dirty = list_dirty_revisions(&reopened).unwrap();
    assert!(dirty
        .iter()
        .any(|d| d.domain == SyncDomain::Books && d.entity_id == book.id && d.field == "lifecycle"));
    assert!(dirty.iter().any(|d| {
        d.domain == SyncDomain::Collections && d.entity_id == col2.id && d.field == "lifecycle"
    }));

    // Reconnecting transitions cleanly back to Active without losing pending dirty work.
    let reconnected = set_connected(&reopened).unwrap();
    assert_eq!(reconnected.capture_state, CaptureState::Active);
    assert_eq!(list_dirty_revisions(&reopened).unwrap(), dirty);
}

#[test]
fn concurrent_desktop_and_mcp_connections_allocate_distinct_monotonic_versions() {
    let dir = TempDir::new().unwrap();
    let desktop_db = Db::init(dir.path()).unwrap();
    capture_initial_library(&desktop_db).unwrap();

    let epub = dir.path().join("shared.epub");
    write_fixture_epub(&epub, "Shared Book", "Author", false);
    let book = books::do_import_epub(epub.to_str().unwrap(), &desktop_db).unwrap();

    let mcp_db = Db::open_readwrite(&dir.path().join("quill.db")).unwrap();
    let barrier = Arc::new(Barrier::new(2));

    let b1 = Arc::clone(&barrier);
    let book_id_a = book.id.clone();
    let db_a = desktop_db.clone();
    let t_desktop = std::thread::spawn(move || {
        b1.wait();
        for i in 1..=15 {
            books::do_update_reading_progress(
                &book_id_a,
                i * 4,
                Some(&format!("epubcfi(/6/{})", i * 2)),
                &db_a,
            )
            .unwrap();
            let col = collections::do_create_collection(&format!("Desktop {i}"), &db_a).unwrap();
            collections::do_add_book_to_collection(&col.id, &book_id_a, &db_a).unwrap();
        }
    });

    let b2 = Arc::clone(&barrier);
    let book_id_b = book.id.clone();
    let db_b = mcp_db.clone();
    let t_mcp = std::thread::spawn(move || {
        b2.wait();
        for i in 1..=15 {
            books::do_update_book(
                &book_id_b,
                Some(&format!("MCP Title {i}")),
                None,
                None,
                None,
                &db_b,
            )
            .unwrap();
            let col = collections::do_create_collection(&format!("MCP {i}"), &db_b).unwrap();
            collections::do_add_book_to_collection(&col.id, &book_id_b, &db_b).unwrap();
        }
    });

    t_desktop.join().unwrap();
    t_mcp.join().unwrap();

    assert_visible_matches_projection(&desktop_db);

    // Every surviving authoring pair across all created collections must be strictly distinct!
    let rep = load_replica_state(&desktop_db).unwrap();
    assert_eq!(rep.collections.len(), 30);
    let mut seen_authors: BTreeSet<AuthoringPair> = BTreeSet::new();
    for col in rep.collections.values() {
        for c in col.lifecycle.candidates() {
            assert!(seen_authors.insert(c.author), "duplicate author {}", c.author);
        }
        for c in col.name.candidates() {
            assert!(seen_authors.insert(c.author), "duplicate author {}", c.author);
        }
        for c in col.sort_order.candidates() {
            assert!(seen_authors.insert(c.author), "duplicate author {}", c.author);
        }
    }
    assert_eq!(seen_authors.len(), 90);
}

#[test]
fn stale_child_inserts_after_parent_delete_rejected_both_orderings_across_connections() {
    // Exercise both Inactive (sync off) and Active (recording) libraries.
    for active_sync in [false, true] {
        let dir = TempDir::new().unwrap();
        let db_a = Db::init(dir.path()).unwrap();
        let db_b = Db::open_readwrite(&dir.path().join("quill.db")).unwrap();
        if active_sync {
            capture_initial_library(&db_a).unwrap();
        }

        let epub_path = dir.path().join("src-stale.epub");
        write_fixture_epub(&epub_path, "Stale Parent Book", "Author", false);
        let epub_str = epub_path.to_str().unwrap();

        // --- Order A: parent delete on db_a BEFORE stale child inserts on db_b ---
        let b_del = books::do_import_epub(epub_str, &db_a).unwrap();
        let b_live = books::do_import_epub(epub_str, &db_a).unwrap();
        let col_live = collections::do_create_collection("Live Col", &db_a).unwrap();
        let col_del = collections::do_create_collection("Del Col", &db_a).unwrap();
        let chat_on_del_book =
            chats::do_create_chat(&b_del.id, Some("Book Chat"), None, &db_a).unwrap();
        let chat_standalone =
            chats::do_create_chat(&b_live.id, Some("Standalone Chat"), None, &db_a).unwrap();

        books::do_delete_book(&b_del.id, &db_a).unwrap();
        collections::do_delete_collection(&col_del.id, &db_a).unwrap();
        chats::do_delete_chat(&chat_standalone.id, &db_a).unwrap();

        let state_before = load_local_state(&db_a).unwrap();
        let dirty_before = list_dirty_revisions(&db_a).unwrap();
        let proj_before = load_replica_state(&db_a).unwrap().project();

        // Every stale child insert against deleted parents must fail atomically.
        assert!(bookmarks::do_add_bookmark(&b_del.id, "epubcfi(/6/4)", Some("Late"), &db_b).is_err());
        assert!(bookmarks::do_add_highlight(
            &b_del.id,
            "epubcfi(/6/4!/2)",
            Some("yellow"),
            Some("Late note"),
            Some("quote"),
            &db_b,
        )
        .is_err());
        assert!(vocab::do_add_vocab_word(
            &b_del.id,
            "ephemeral",
            "short-lived",
            None,
            None,
            None,
            &db_b,
        )
        .is_err());
        assert!(collections::do_add_book_to_collection(&col_live.id, &b_del.id, &db_b).is_err());
        assert!(collections::do_add_book_to_collection(&col_del.id, &b_live.id, &db_b).is_err());
        // Batch membership with one live + one deleted book must reject the entire batch atomically.
        assert!(collections::do_add_books_to_collection(
            &col_live.id,
            &[b_live.id.clone(), b_del.id.clone()],
            &db_b,
        )
        .is_err());
        assert!(collections::do_add_books_to_collection(
            &col_del.id,
            &[b_live.id.clone()],
            &db_b,
        )
        .is_err());
        assert!(chats::do_create_chat(&b_del.id, Some("Late Chat"), None, &db_b).is_err());
        // Late assistant replies to both book-cascade-deleted and directly deleted chats must fail.
        assert!(chats::do_save_chat_message(
            &chat_on_del_book.id,
            "assistant",
            "Late reply on deleted book chat",
            None,
            None,
            &db_b,
        )
        .is_err());
        assert!(chats::do_save_chat_message(
            &chat_standalone.id,
            "assistant",
            "Late reply on deleted standalone chat",
            None,
            None,
            &db_b,
        )
        .is_err());

        // Zero leaked live rows, zero history changes, zero counter bumps, zero resurrection.
        {
            let conn = db_a.reader();
            let orphan_bm: i64 = conn
                .query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get(0))
                .unwrap();
            let orphan_hl: i64 = conn
                .query_row("SELECT COUNT(*) FROM highlights", [], |r| r.get(0))
                .unwrap();
            let orphan_vocab: i64 = conn
                .query_row("SELECT COUNT(*) FROM vocab_words", [], |r| r.get(0))
                .unwrap();
            let orphan_mem: i64 = conn
                .query_row("SELECT COUNT(*) FROM collection_books", [], |r| r.get(0))
                .unwrap();
            let orphan_chats: i64 = conn
                .query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                .unwrap();
            let orphan_msgs: i64 = conn
                .query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                (orphan_bm, orphan_hl, orphan_vocab, orphan_mem, orphan_chats, orphan_msgs),
                (0, 0, 0, 0, 0, 0),
                "stale child inserts leaked live SQLite rows (active_sync={active_sync})"
            );
        }
        assert_eq!(load_local_state(&db_a).unwrap().counter, state_before.counter);
        assert_eq!(list_dirty_revisions(&db_a).unwrap(), dirty_before);
        let proj_after = load_replica_state(&db_a).unwrap().project();
        assert_eq!(proj_after, proj_before);
        if active_sync {
            assert!(!proj_after.books.contains_key(&b_del.id));
            assert!(!proj_after.chats.contains_key(&chat_on_del_book.id));
            assert!(!proj_after.chats.contains_key(&chat_standalone.id));
            assert!(proj_after.chat_messages.is_empty());
            assert_visible_matches_projection(&db_a);
        }

        // --- Order B: child inserts on db_b BEFORE parent delete on db_a ---
        let bm = bookmarks::do_add_bookmark(&b_live.id, "epubcfi(/6/8)", Some("Before del"), &db_b)
            .unwrap();
        let hl = bookmarks::do_add_highlight(
            &b_live.id,
            "epubcfi(/6/8!/2)",
            Some("green"),
            Some("note"),
            Some("text"),
            &db_b,
        )
        .unwrap();
        let vw = vocab::do_add_vocab_word(
            &b_live.id,
            "transient",
            "passing",
            None,
            None,
            None,
            &db_b,
        )
        .unwrap();
        collections::do_add_book_to_collection(&col_live.id, &b_live.id, &db_b).unwrap();
        let ch = chats::do_create_chat(&b_live.id, Some("Order B Chat"), None, &db_b).unwrap();
        let msg = chats::do_save_chat_message(&ch.id, "user", "Hi", None, None, &db_b).unwrap();
        let counter_after_children = load_local_state(&db_a).unwrap().counter;
        if active_sync {
            assert!(counter_after_children > state_before.counter);
        }

        books::do_delete_book(&b_live.id, &db_a).unwrap();
        let counter_after_del = load_local_state(&db_a).unwrap().counter;
        if active_sync {
            assert!(counter_after_del > counter_after_children);
            assert_visible_matches_projection(&db_a);
            let proj = load_replica_state(&db_a).unwrap().project();
            assert!(!proj.books.contains_key(&b_live.id));
            assert!(!proj.bookmarks.contains_key(&bm.id));
            assert!(!proj.highlights.contains_key(&hl.id));
            assert!(!proj.vocab_words.contains_key(&vw.id));
            assert!(!proj.chats.contains_key(&ch.id));
            assert!(!proj.chat_messages.contains_key(&msg.id));
            assert!(proj.collection_memberships.is_empty());
        }
        {
            let conn = db_a.reader();
            let remaining_books: i64 = conn
                .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
                .unwrap();
            let remaining_msgs: i64 = conn
                .query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))
                .unwrap();
            assert_eq!((remaining_books, remaining_msgs), (0, 0));
        }
    }

    // --- Live unseeded book during CaptureState::Capturing remains writable while deleted unseeded book rejects ---
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    let epub_path = dir.path().join("capturing.epub");
    write_fixture_epub(&epub_path, "Unseeded Book", "Author", false);
    let epub_str = epub_path.to_str().unwrap();
    let b_keep = books::do_import_epub(epub_str, &db).unwrap();
    let b_drop = books::do_import_epub(epub_str, &db).unwrap();
    let col = collections::do_create_collection("During Capture", &db).unwrap();

    let pending = begin_initial_capture(&db).unwrap();
    assert_eq!(pending.len(), 2);

    // b_keep is live and unseeded: child inserts must succeed and be picked up by capture_initial_book.
    let bm = bookmarks::do_add_bookmark(&b_keep.id, "epubcfi(/6/6)", Some("Mid"), &db).unwrap();
    collections::do_add_book_to_collection(&col.id, &b_keep.id, &db).unwrap();
    let ch = chats::do_create_chat(&b_keep.id, Some("Mid Chat"), None, &db).unwrap();
    let msg = chats::do_save_chat_message(&ch.id, "user", "Mid Q", None, None, &db).unwrap();

    // Delete unseeded b_drop, then verify stale child insert against it fails atomically.
    books::do_delete_book(&b_drop.id, &db).unwrap();
    assert!(bookmarks::do_add_bookmark(&b_drop.id, "epubcfi(/6/6)", Some("Stale"), &db).is_err());

    finish_initial_capture(&db).unwrap();
    assert_visible_matches_projection(&db);
    let proj = load_replica_state(&db).unwrap().project();
    assert!(proj.books.contains_key(&b_keep.id));
    assert!(!proj.books.contains_key(&b_drop.id));
    assert!(proj.bookmarks.contains_key(&bm.id));
    assert!(proj.chats.contains_key(&ch.id));
    assert!(proj.chat_messages.contains_key(&msg.id));
    assert!(proj
        .collection_memberships
        .iter()
        .any(|m| m.collection_id == col.id && m.book_id == b_keep.id));
}

#[tokio::test]
async fn ordered_dispatch_preserves_last_page_across_bursts_delays_backward_and_shutdown() {
    let dir = TempDir::new().unwrap();
    let core = boot(
        BootConfig {
            app_data_base_dir: dir.path().join("appdata"),
            log_dir: dir.path().join("logs"),
            is_dev: true,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: None,
        },
        Arc::new(NoopHost),
    )
    .unwrap();
    capture_initial_library(&core.db).unwrap();

    let pdf_path = dir.path().join("rapid.pdf");
    write_fixture_pdf(&pdf_path, "Rapid Nav PDF");
    let book = books::do_import_pdf(pdf_path.to_str().unwrap(), &core.db).unwrap();

    // 1. 20 bursts of 25 overlapping `update_reading_progress` dispatch futures
    //    (forward 1..=20 then backward 19..=15), awaited in both forward and
    //    reverse poll orders — final submitted page (15) must win every burst.
    for burst in 0..20 {
        let mut pages: Vec<i32> = (1..=20).collect();
        pages.extend((15..=19).rev());
        assert_eq!(pages.len(), 25);

        let mut futs = Vec::with_capacity(25);
        for page in &pages {
            let args = serde_json::json!({
                "id": book.id,
                "progress": page * 4,
                "cfi": format!("pdf:v1:p{page}"),
            })
            .to_string();
            futs.push(crate::dispatch::dispatch(
                Arc::clone(&core),
                "update_reading_progress",
                &args,
            ));
        }

        if burst % 2 == 1 {
            futs.reverse();
        }
        for fut in futs {
            fut.await.unwrap();
        }

        let got: serde_json::Value = crate::dispatch::dispatch(
            Arc::clone(&core),
            "get_book",
            &serde_json::json!({ "id": book.id }).to_string(),
        )
        .await
        .unwrap();
        assert_eq!(got["progress"].as_i64(), Some(60), "burst {burst}");
        assert_eq!(got["current_cfi"].as_str(), Some("pdf:v1:p15"), "burst {burst}");

        let proj = load_replica_state(&core.db).unwrap().project();
        let rs = proj.reading_states[&book.id].projected.as_ref().unwrap();
        assert_eq!(rs.progress, 60, "burst {burst}");
        assert_eq!(rs.locator.as_deref(), Some("pdf:v1:p15"), "burst {burst}");
    }

    // 2. Intentionally delayed earlier save (page 20) overlapped by a backward
    //    move (page 5): page 5 must commit last and win in SQLite & history.
    let gate_entered = Arc::new(Barrier::new(2));
    let gate_release = Arc::new(Barrier::new(2));
    {
        let entered = Arc::clone(&gate_entered);
        let release = Arc::clone(&gate_release);
        core.write_queue.enqueue_test_hook(Box::new(move || {
            entered.wait();
            release.wait();
        }));
    }
    gate_entered.wait();

    let fut_early = crate::dispatch::dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &serde_json::json!({
            "id": book.id,
            "progress": 80,
            "cfi": "pdf:v1:p20",
        })
        .to_string(),
    );
    let fut_backward = crate::dispatch::dispatch(
        Arc::clone(&core),
        "update_reading_progress",
        &serde_json::json!({
            "id": book.id,
            "progress": 20,
            "cfi": "pdf:v1:p5",
        })
        .to_string(),
    );
    gate_release.wait();
    fut_backward.await.unwrap();
    fut_early.await.unwrap();

    assert_visible_matches_projection(&core.db);
    let proj = load_replica_state(&core.db).unwrap().project();
    let rs = proj.reading_states[&book.id].projected.as_ref().unwrap();
    assert_eq!(rs.progress, 20);
    assert_eq!(rs.locator.as_deref(), Some("pdf:v1:p5"));

    // 3. Fire-and-forget burst followed immediately by `core.shutdown()` while
    //    earlier writes are still blocked: shutdown must drain the final save.
    let close_entered = Arc::new(Barrier::new(2));
    let close_release = Arc::new(Barrier::new(2));
    {
        let entered = Arc::clone(&close_entered);
        let release = Arc::clone(&close_release);
        core.write_queue.enqueue_test_hook(Box::new(move || {
            entered.wait();
            release.wait();
        }));
    }
    close_entered.wait();

    for page in 33..=42 {
        // Drop each future immediately (simulating fire-and-forget renderer IPC).
        drop(crate::dispatch::dispatch(
            Arc::clone(&core),
            "update_reading_progress",
            &serde_json::json!({
                "id": book.id,
                "progress": page,
                "cfi": format!("pdf:v1:p{page}"),
            })
            .to_string(),
        ));
    }

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(25));
        close_release.wait();
    });

    // `shutdown()` runs synchronously on app quit (`will-quit`) and must block
    // until all queued writes commit.
    let core_for_shutdown = Arc::clone(&core);
    tokio::task::spawn_blocking(move || core_for_shutdown.shutdown())
        .await
        .unwrap();
    releaser.join().unwrap();

    let (status, progress, cfi): (String, i32, Option<String>) = core
        .db
        .reader()
        .query_row(
            "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
            params![book.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "reading");
    assert_eq!(progress, 42);
    assert_eq!(cfi.as_deref(), Some("pdf:v1:p42"));
    assert_visible_matches_projection(&core.db);
}

#[test]
fn opening_finished_book_preserves_status_and_allows_deliberate_reread() {
    for active_sync in [false, true] {
        let dir = TempDir::new().unwrap();
        let db = Db::init(dir.path()).unwrap();
        if active_sync {
            capture_initial_library(&db).unwrap();
        }

        let pdf_path = dir.path().join("fin.pdf");
        write_fixture_pdf(&pdf_path, "Finished PDF");
        let pdf_str = pdf_path.to_str().unwrap();
        let epub_path = dir.path().join("fin.epub");
        write_fixture_epub(&epub_path, "Finished EPUB", "Author", false);
        let epub_str = epub_path.to_str().unwrap();

        // 1. Unopened PDF marked Finished (NULL CFI), then opened -> initial layout (100, pdf:v1:p100).
        let pdf_null = books::do_import_pdf(pdf_str, &db).unwrap();
        books::do_mark_finished(&pdf_null.id, &db).unwrap();
        let counter_before = load_local_state(&db).unwrap().counter;
        books::do_update_reading_progress_with_options(
            &pdf_null.id,
            100,
            Some("pdf:v1:p100"),
            true,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &pdf_null.id).unwrap();
        assert_eq!((row.status.as_str(), row.progress, row.current_cfi.as_deref()), ("finished", 100, None));
        assert_eq!(load_local_state(&db).unwrap().counter, counter_before);

        // Deliberate backward navigation (reread) from page 100 -> page 99 transitions to Reading.
        books::do_update_reading_progress_with_options(
            &pdf_null.id,
            99,
            Some("pdf:v1:p99"),
            false,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &pdf_null.id).unwrap();
        assert_eq!(
            (row.status.as_str(), row.progress, row.current_cfi.as_deref()),
            ("reading", 99, Some("pdf:v1:p99"))
        );

        // 2. Unopened EPUB marked Finished (NULL CFI), then opened -> initial layout (0, epubcfi(/6/4)).
        let epub_null = books::do_import_epub(epub_str, &db).unwrap();
        books::do_mark_finished(&epub_null.id, &db).unwrap();
        let counter_before = load_local_state(&db).unwrap().counter;
        books::do_update_reading_progress_with_options(
            &epub_null.id,
            0,
            Some("epubcfi(/6/4!/4/2)"),
            true,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &epub_null.id).unwrap();
        assert_eq!((row.status.as_str(), row.progress, row.current_cfi.as_deref()), ("finished", 100, None));
        assert_eq!(load_local_state(&db).unwrap().counter, counter_before);

        // Deliberate page turn on unopened Finished EPUB transitions to Reading.
        books::do_update_reading_progress_with_options(
            &epub_null.id,
            4,
            Some("epubcfi(/6/4!/4/8)"),
            false,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &epub_null.id).unwrap();
        assert_eq!(
            (row.status.as_str(), row.progress, row.current_cfi.as_deref()),
            ("reading", 4, Some("epubcfi(/6/4!/4/8)"))
        );

        // 3. Previously read EPUB & PDF with saved locators marked Finished, then reopened with
        //    both exact and reflowed initial layout callbacks -> stay Finished with zero edits.
        let epub_saved = books::do_import_epub(epub_str, &db).unwrap();
        books::do_update_reading_progress(&epub_saved.id, 88, Some("epubcfi(/6/38!/4/2)"), &db)
            .unwrap();
        books::do_mark_finished(&epub_saved.id, &db).unwrap();
        let counter_before = load_local_state(&db).unwrap().counter;
        books::do_update_reading_progress_with_options(
            &epub_saved.id,
            85,
            Some("epubcfi(/6/38!/4/2/1:12)"),
            true,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &epub_saved.id).unwrap();
        assert_eq!(
            (row.status.as_str(), row.progress, row.current_cfi.as_deref()),
            ("finished", 100, Some("epubcfi(/6/38!/4/2)"))
        );
        assert_eq!(load_local_state(&db).unwrap().counter, counter_before);

        // Deliberate jump back to Chapter 1 transitions saved-locator Finished book to Reading.
        books::do_update_reading_progress_with_options(
            &epub_saved.id,
            2,
            Some("epubcfi(/6/4!/4/2)"),
            false,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &epub_saved.id).unwrap();
        assert_eq!(
            (row.status.as_str(), row.progress, row.current_cfi.as_deref()),
            ("reading", 2, Some("epubcfi(/6/4!/4/2)"))
        );

        // 4. Unread book opening transition (`Unread -> Reading`) is preserved on initial layout,
        //    and a second initial-layout reflow on a Reading book emits zero edits.
        let unread_book = books::do_import_pdf(pdf_str, &db).unwrap();
        assert_eq!(unread_book.status, "unread");
        books::do_update_reading_progress_with_options(
            &unread_book.id,
            0,
            Some("pdf:v1:p1"),
            true,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &unread_book.id).unwrap();
        assert_eq!((row.status.as_str(), row.progress, row.current_cfi.as_deref()), ("reading", 0, None));

        books::do_update_reading_progress(&unread_book.id, 30, Some("pdf:v1:p30"), &db).unwrap();
        let counter_before = load_local_state(&db).unwrap().counter;
        books::do_update_reading_progress_with_options(
            &unread_book.id,
            29,
            Some("pdf:v1:p29"),
            true,
            &db,
        )
        .unwrap();
        let row = books::query_book(&db, &unread_book.id).unwrap();
        assert_eq!(
            (row.status.as_str(), row.progress, row.current_cfi.as_deref()),
            ("reading", 30, Some("pdf:v1:p30"))
        );
        assert_eq!(load_local_state(&db).unwrap().counter, counter_before);

        if active_sync {
            assert_visible_matches_projection(&db);
        } else {
            assert_eq!(load_local_state(&db).unwrap().counter, 0);
            assert!(list_dirty_revisions(&db).unwrap().is_empty());
        }
    }
}

#[test]
fn load_replica_state_snapshot_is_atomic_under_concurrent_cross_connection_writes() {
    let dir = TempDir::new().unwrap();
    let db_reader = Db::init(dir.path()).unwrap();
    capture_initial_library(&db_reader).unwrap();

    let epub_path = dir.path().join("atomic-snap.epub");
    write_fixture_epub(&epub_path, "Rev 0", "Author", false);
    let book = books::do_import_epub(epub_path.to_str().unwrap(), &db_reader).unwrap();
    books::do_update_reading_progress(&book.id, 0, Some("epubcfi(/6/0)"), &db_reader).unwrap();

    let db_writer = Db::open_readwrite(&dir.path().join("quill.db")).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    let w_barrier = Arc::clone(&barrier);
    let w_done = Arc::clone(&done);
    let w_book_id = book.id.clone();
    let writer = std::thread::spawn(move || {
        let _finish_guard = SetOnDrop(w_done);
        w_barrier.wait();
        for rev in 1..=200 {
            let title = format!("Rev {rev}");
            let cfi = format!("epubcfi(/6/{rev})");
            let progress = (rev % 100) as u8;
            with_synced_tx(&db_writer, |tx, ctx| {
                let now = chrono::Utc::now().timestamp_millis();
                tx.execute(
                    "UPDATE books SET title = ?1, status = 'reading', progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
                    params![title, i32::from(progress), cfi, now, w_book_id],
                )?;
                ctx.record_book_title(tx, &w_book_id, title.clone())?;
                ctx.record_reading_position(
                    tx,
                    &w_book_id,
                    ReadingPosition::new(ReadingStatus::Reading, progress, Some(cfi.clone()))
                        .unwrap(),
                )?;
                Ok(())
            })
            .unwrap();
        }
    });

    barrier.wait();
    let mut snapshots_checked = 0usize;
    for _ in 0..4000 {
        let proj = load_replica_state(&db_reader).unwrap().project();
        let title = proj.books[&book.id].title.as_deref().unwrap();
        let locator = proj.reading_states[&book.id]
            .projected
            .as_ref()
            .unwrap()
            .locator
            .as_deref()
            .unwrap();
        let title_rev = title.strip_prefix("Rev ").unwrap();
        let loc_rev = locator
            .strip_prefix("epubcfi(/6/")
            .and_then(|s| s.strip_suffix(')'))
            .unwrap();
        assert_eq!(
            title_rev, loc_rev,
            "torn snapshot across sync_books and sync_reading_states: title={title:?}, locator={locator:?}"
        );
        snapshots_checked += 1;
        if done.load(std::sync::atomic::Ordering::Acquire) && snapshots_checked >= 200 {
            break;
        }
    }

    writer.join().unwrap();
    assert!(snapshots_checked >= 200);
}

#[test]
fn test_publish_helper_rejects_confirmation_when_newer_dirty_revisions_exist() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let epub_path = dir.path().join("pub-guard.epub");
    write_fixture_epub(&epub_path, "Baseline Book", "Author", false);
    let book = books::do_import_epub(epub_path.to_str().unwrap(), &db).unwrap();
    let hl = bookmarks::do_add_highlight(
        &book.id,
        "epubcfi(/6/4!/2)",
        Some("yellow"),
        Some("Note A"),
        Some("passage"),
        &db,
    )
    .unwrap();
    let vw = vocab::do_add_vocab_word(&book.id, "guard", "protect", None, None, None, &db).unwrap();

    // Confirm clean baseline A.
    let seq_a = load_local_state(&db).unwrap().revision_seq;
    mark_revisions_published_up_to(&db, seq_a).unwrap();
    assert!(list_dirty_revisions(&db).unwrap().is_empty());

    // Snapshot B: note B + review 1.
    bookmarks::do_update_highlight_note(&hl.id, "Note B", &db).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "learning", Some(1_700_000_000_000), &db).unwrap();
    let seq_b = load_local_state(&db).unwrap().revision_seq;

    // Subsequent local edits C: note C + review 2 advance coalesced dirty rows past seq_b.
    bookmarks::do_update_highlight_note(&hl.id, "Note C", &db).unwrap();
    vocab::do_update_vocab_mastery(&vw.id, "mastered", Some(1_700_000_500_000), &db).unwrap();
    let dirty_before = list_dirty_revisions(&db).unwrap();

    // Attempting to confirm stale seq_b while newer dirty revisions exist must fail closed
    // without deleting or corrupting dirty bases / review deltas.
    let err = mark_revisions_published_up_to(&db, seq_b).unwrap_err();
    assert!(err.to_string().contains("newer dirty revision"));
    assert_eq!(list_dirty_revisions(&db).unwrap(), dirty_before);
}

#[test]
fn sqlite_chat_message_order_overflow_at_i64_max_leaves_state_and_counter_unchanged() {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    capture_initial_library(&db).unwrap();

    let epub_path = dir.path().join("chat-max.epub");
    write_fixture_epub(&epub_path, "Max Order Book", "Author", false);
    let book = books::do_import_epub(epub_path.to_str().unwrap(), &db).unwrap();
    let chat = chats::do_create_chat(&book.id, Some("Max Thread"), None, &db).unwrap();
    let seed_msg = chats::do_save_chat_message(&chat.id, "user", "Seed", None, None, &db).unwrap();

    // Advance the seeded message's persisted order to `i64::MAX` (max valid signed SQLite order).
    {
        let conn = db.conn.lock().unwrap();
        let raw: String = conn
            .query_row(
                "SELECT record_json FROM sync_chat_messages WHERE id = ?1",
                params![seed_msg.id],
                |r| r.get(0),
            )
            .unwrap();
        let mut rec: crate::sync::merge::ChatMessageRecord = serde_json::from_str(&raw).unwrap();
        rec.order = i64::MAX as u64;
        rec.validate().unwrap();
        let updated_json = serde_json::to_string(&rec).unwrap();
        conn.execute(
            "UPDATE sync_chat_messages SET msg_order = ?1, record_json = ?2 WHERE id = ?3",
            params![i64::MAX, updated_json, seed_msg.id],
        )
        .unwrap();
    }

    let local_before = load_local_state(&db).unwrap();
    let replica_before = load_replica_state(&db).unwrap();
    let dirty_before = list_dirty_revisions(&db).unwrap();
    let msgs_before = chats::query_chat_messages(&db, &chat.id).unwrap();
    let chat_updated_before: i64 = db
        .reader()
        .query_row(
            "SELECT updated_at FROM chats WHERE id = ?1",
            params![chat.id],
            |r| r.get(0),
        )
        .unwrap();

    // Check in-transaction counter is NOT even allocated before returning error.
    let pre_alloc_counter_ok = with_synced_tx(&db, |tx, ctx| {
        let before = ctx.counter();
        let res = ctx.record_chat_message_created(
            tx,
            "msg-direct-overflow",
            &chat.id,
            "assistant",
            "Should fail before alloc",
            None,
            None,
            1_700_000_000_999,
        );
        assert!(res.is_err());
        assert_eq!(
            ctx.counter(),
            before,
            "record_chat_message_created must fail before allocating a counter"
        );
        Ok(true)
    })
    .unwrap();
    assert!(pre_alloc_counter_ok);

    // End-to-end command write must fail cleanly and roll back all live + sync state.
    let err = chats::do_save_chat_message(
        &chat.id,
        "assistant",
        "Overflow reply",
        None,
        None,
        &db,
    )
    .unwrap_err();
    assert!(err.to_string().contains("invalid chat message order"));

    assert_eq!(load_local_state(&db).unwrap().counter, local_before.counter);
    assert_eq!(
        load_local_state(&db).unwrap().revision_seq,
        local_before.revision_seq
    );
    assert_eq!(load_replica_state(&db).unwrap(), replica_before);
    assert_eq!(list_dirty_revisions(&db).unwrap(), dirty_before);
    let msgs_after = chats::query_chat_messages(&db, &chat.id).unwrap();
    assert_eq!(msgs_after.len(), msgs_before.len());
    assert_eq!(msgs_after[0].id, seed_msg.id);
    let chat_updated_after: i64 = db
        .reader()
        .query_row(
            "SELECT updated_at FROM chats WHERE id = ?1",
            params![chat.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chat_updated_after, chat_updated_before);
}
