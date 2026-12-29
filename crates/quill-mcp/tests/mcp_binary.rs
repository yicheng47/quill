#![cfg(all(debug_assertions, target_os = "macos"))]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rusqlite::params;
use tempfile::TempDir;

fn mcp_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_quill-mcp"))
}

fn seed_db(home: &std::path::Path) -> rusqlite::Connection {
    let app_data = quill_core::paths::macos_app_data_dir(home, true);
    std::fs::create_dir_all(&app_data).expect("mkdir app_data");

    let _db = quill_core::db::Db::init(&app_data).expect("init db");

    let conn = rusqlite::Connection::open(app_data.join("quill.db")).expect("reopen");
    let now: i64 = 1_700_000_000_000;
    conn.execute(
        "INSERT INTO collections (id, name, sort_order, created_at, updated_at)
         VALUES ('c1','Integration Test Collection',0,?1,?1)",
        params![now],
    )
    .expect("seed row");
    conn
}

fn read_line(reader: &mut BufReader<std::process::ChildStdout>) -> String {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => panic!("EOF before line"),
        Ok(_) => line,
        Err(e) => panic!("read_line: {e}"),
    }
}

fn run_mcp_session(args: &[&str]) {
    let home = TempDir::new().unwrap();
    let _seeded = seed_db(home.path());

    let binary = mcp_binary();
    assert!(binary.exists(), "quill-mcp binary not built at {}", binary.display());

    let mut child = Command::new(&binary)
        .args(args)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn quill-mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"integration-test","version":"0"}}}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized","params":{{}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"get_collections","arguments":{{}}}}}}"#
    )
    .unwrap();
    drop(stdin);

    let init_line = read_line(&mut reader);
    let init_resp: serde_json::Value =
        serde_json::from_str(&init_line).expect("parse initialize response");
    assert_eq!(init_resp["id"], serde_json::json!(1));
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "quill");
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());

    let list_line = read_line(&mut reader);
    let list_resp: serde_json::Value =
        serde_json::from_str(&list_line).expect("parse tools/list response");
    let tools = list_resp["result"]["tools"].as_array().expect("tools array");
    let names: std::collections::BTreeSet<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    let expected: std::collections::BTreeSet<&str> = [
        "list_books",
        "get_book",
        "get_collections",
        "get_highlights",
        "get_bookmarks",
        "get_vocab_words",
        "get_vocab_stats",
        "get_chat_history",
        "add_book",
        "update_book",
        "delete_book",
        "create_collection",
        "rename_collection",
        "delete_collection",
        "add_book_to_collection",
        "remove_book_from_collection",
    ]
    .iter()
    .copied()
    .collect();
    assert_eq!(names, expected, "tool registry diverged from spec");

    let call_line = read_line(&mut reader);
    let call_resp: serde_json::Value =
        serde_json::from_str(&call_line).expect("parse tools/call response");
    assert_eq!(call_resp["id"], serde_json::json!(3));
    let body = call_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let payload: serde_json::Value =
        serde_json::from_str(body).expect("parse collections payload");
    assert_eq!(payload[0]["name"], "Integration Test Collection");

    let status = child.wait().expect("wait child");
    assert!(status.success(), "quill-mcp exited with {status:?}");
}

#[test]
fn quill_mcp_initialize_lists_tools_and_calls_get_collections() {
    run_mcp_session(&["mcp"]);
}

#[test]
fn quill_mcp_accepts_no_subcommand_argument() {
    run_mcp_session(&[]);
}

#[test]
fn quill_mcp_errors_clearly_when_db_missing() {
    let home = TempDir::new().unwrap();
    let binary = mcp_binary();
    assert!(binary.exists(), "quill-mcp binary not built at {}", binary.display());

    let out = Command::new(&binary)
        .arg("mcp")
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run quill-mcp");

    assert!(!out.status.success(), "should exit non-zero when DB is missing");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no library found"),
        "expected user-facing error on stderr, got: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "stdout must stay clean (it's the MCP wire); got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn write_minimal_epub(path: &std::path::Path, title: &str) {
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

    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="uid">urn:uuid:mcp-{title}</dc:identifier>
    <dc:title>{title}</dc:title>
    <dc:creator>MCP Author</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="ch1"/>
  </spine>
</package>"#
    );
    let ch1 = b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Hello</p></body></html>";
    let ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap><navPoint id="n1" playOrder="1"><navLabel><text>Ch 1</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap>
</ncx>"#;

    let entries: [(&str, &[u8]); 5] = [
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container_xml),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/ch1.xhtml", ch1),
        ("OEBPS/toc.ncx", ncx),
    ];

    let mut buf = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let nb = name.as_bytes();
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
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(nb);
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
        central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(nb);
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
    std::fs::write(path, &buf).unwrap();
}

#[test]
fn quill_mcp_writes_with_desktop_closed_record_sync_history_and_finish_semantics() {
    let home = TempDir::new().unwrap();
    let app_data = quill_core::paths::macos_app_data_dir(home.path(), true);
    std::fs::create_dir_all(&app_data).unwrap();

    // Initialize via desktop Db::init, enable MCP writes and local sync capture, then close desktop DB.
    let epub_path = home.path().join("mcp-added.epub");
    write_minimal_epub(&epub_path, "MCP Added Book");
    {
        let db = quill_core::db::Db::init(&app_data).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('mcp_write_enabled', 'true')",
                [],
            )
            .unwrap();
        }
        quill_core::sync::capture::capture_initial_library(&db).unwrap();
    } // Desktop DB completely closed!

    let binary = mcp_binary();
    let mut child = Command::new(&binary)
        .arg("mcp")
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn quill-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"integration-test","version":"0"}}}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized","params":{{}}}}"#
    )
    .unwrap();
    let _init = read_line(&mut reader);

    // 1. Add book via standalone MCP while desktop is closed.
    let add_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "add_book",
            "arguments": { "file_path": epub_path.to_string_lossy() }
        }
    });
    writeln!(stdin, "{add_req}").unwrap();
    let add_resp: serde_json::Value = serde_json::from_str(&read_line(&mut reader)).unwrap();
    let added_book: serde_json::Value =
        serde_json::from_str(add_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let book_id = added_book["id"].as_str().unwrap().to_string();

    // 2. Mark book finished + rename via MCP update_book (must set progress=100!).
    let upd_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "update_book",
            "arguments": {
                "book_id": book_id,
                "title": "MCP Updated Title",
                "status": "finished"
            }
        }
    });
    writeln!(stdin, "{upd_req}").unwrap();
    let upd_resp: serde_json::Value = serde_json::from_str(&read_line(&mut reader)).unwrap();
    let updated_book: serde_json::Value =
        serde_json::from_str(upd_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(updated_book["title"], serde_json::json!("MCP Updated Title"));
    assert_eq!(updated_book["status"], serde_json::json!("finished"));
    assert_eq!(updated_book["progress"], serde_json::json!(100));

    // 3. Create collection and attach book via MCP.
    let col_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "create_collection",
            "arguments": { "name": "MCP Shelf" }
        }
    });
    writeln!(stdin, "{col_req}").unwrap();
    let col_resp: serde_json::Value = serde_json::from_str(&read_line(&mut reader)).unwrap();
    let col_json: serde_json::Value =
        serde_json::from_str(col_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let col_id = col_json["id"].as_str().unwrap().to_string();

    let attach_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "add_book_to_collection",
            "arguments": { "collection_id": col_id, "book_id": book_id }
        }
    });
    writeln!(stdin, "{attach_req}").unwrap();
    let _attach_resp = read_line(&mut reader);

    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Reopen desktop DB and verify both visible rows AND sync history + dirty revisions!
    let db = quill_core::db::Db::init(&app_data).unwrap();
    let replica = quill_core::sync::capture::load_replica_state(&db).unwrap();
    let proj = replica.project();
    assert_eq!(
        proj.books[&book_id].title.as_deref(),
        Some("MCP Updated Title")
    );
    let rs = proj.reading_states[&book_id].projected.as_ref().unwrap();
    assert_eq!(rs.status, quill_core::sync::merge::ReadingStatus::Finished);
    assert_eq!(rs.progress, 100);
    assert_eq!(proj.collections[&col_id].name.as_deref(), Some("MCP Shelf"));
    assert_eq!(proj.collections[&col_id].book_ids, vec![book_id.clone()]);

    let dirty = quill_core::sync::capture::list_dirty_revisions(&db).unwrap();
    assert!(!dirty.is_empty());
    assert!(app_data.join(".mcp-notify").exists());
}

#[test]
fn quill_mcp_on_pre_upgrade_v14_db_reads_cleanly_and_refuses_writes_without_migrating() {
    let home = TempDir::new().unwrap();
    let app_data = quill_core::paths::macos_app_data_dir(home.path(), true);
    std::fs::create_dir_all(&app_data).unwrap();
    let db_path = app_data.join("quill.db");

    // Seed a real v14 DB (missing migration 015) with mcp_write_enabled='true'.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES (14);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings (key, value) VALUES ('mcp_write_enabled', 'true');
             CREATE TABLE collections (id TEXT PRIMARY KEY, name TEXT NOT NULL, sort_order INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, updated_by_device TEXT NOT NULL DEFAULT 'migration');
             CREATE TABLE collection_books (collection_id TEXT NOT NULL, book_id TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, updated_by_device TEXT NOT NULL DEFAULT 'migration', PRIMARY KEY (collection_id, book_id));
             INSERT INTO collections (id, name, sort_order, created_at, updated_at) VALUES ('c1', 'V14 Shelf', 0, 1000, 1000);",
        )
        .unwrap();
    }

    let binary = mcp_binary();
    let mut child = Command::new(&binary)
        .arg("mcp")
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn quill-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"integration-test","version":"0"}}}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized","params":{{}}}}"#
    )
    .unwrap();
    let _init = read_line(&mut reader);

    // Read tool works on v14.
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"get_collections","arguments":{{}}}}}}"#
    )
    .unwrap();
    let read_resp: serde_json::Value = serde_json::from_str(&read_line(&mut reader)).unwrap();
    let read_body = read_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(read_body.contains("V14 Shelf"));

    // Write tool fails cleanly without migrating or partially writing.
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"create_collection","arguments":{{"name":"Should Fail"}}}}}}"#
    )
    .unwrap();
    let write_resp: serde_json::Value = serde_json::from_str(&read_line(&mut reader)).unwrap();
    assert!(
        write_resp.get("error").is_some(),
        "expected JSON-RPC error on pre-upgrade write: {write_resp}"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Confirm zero mutations: schema still v14, 1 collection row, no token, no notify file.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let ver: i64 = conn
        .query_row("SELECT version FROM schema_version", [], |r| r.get(0))
        .unwrap();
    let cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM collections", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 14);
    assert_eq!(cnt, 1);
    assert!(!app_data.join(".sync-install-token").exists());
    assert!(!app_data.join(".mcp-notify").exists());
}

#[test]
fn quill_mcp_print_build_identity_matches_compile_time_variant() {
    let binary = mcp_binary();
    let out = Command::new(&binary)
        .arg("--print-build-identity")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run quill-mcp --print-build-identity");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse build identity JSON");
    assert_eq!(
        id["variant"],
        serde_json::json!(quill_core::paths::ACTIVE_BUILD_IDENTITY.variant)
    );
    assert_eq!(
        id["bundleId"],
        serde_json::json!(quill_core::paths::ACTIVE_BUILD_IDENTITY.bundle_id)
    );
    assert_eq!(
        id["icloudContainerId"],
        serde_json::json!(quill_core::paths::ACTIVE_BUILD_IDENTITY.icloud_container_id)
    );
    assert_eq!(
        id["isSyncTestApp"],
        serde_json::json!(quill_core::paths::ACTIVE_BUILD_IDENTITY.is_sync_test_app)
    );
    assert_eq!(
        id["isNightlyIcloud"],
        serde_json::json!(quill_core::paths::ACTIVE_BUILD_IDENTITY.is_nightly_icloud)
    );
}

#[test]
fn quill_mcp_writes_on_never_linked_library_keep_capture_inactive_and_zero_dirty_rows() {
    let home = TempDir::new().unwrap();
    let app_data = quill_core::paths::macos_app_data_dir(home.path(), true);
    std::fs::create_dir_all(&app_data).unwrap();

    {
        let db = quill_core::db::Db::init(&app_data).unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('mcp_write_enabled', 'true')",
            [],
        )
        .unwrap();
    }

    let binary = mcp_binary();
    let mut child = Command::new(&binary)
        .arg("mcp")
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn quill-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"integration-test","version":"0"}}}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized","params":{{}}}}"#
    )
    .unwrap();
    let _init = read_line(&mut reader);

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"create_collection","arguments":{{"name":"Unlinked MCP Shelf"}}}}}}"#
    )
    .unwrap();
    let resp: serde_json::Value = serde_json::from_str(&read_line(&mut reader)).unwrap();
    assert!(resp.get("result").is_some(), "expected MCP write ok: {resp}");
    drop(stdin);
    assert!(child.wait().unwrap().success());

    let db = quill_core::db::Db::init(&app_data).unwrap();
    assert_eq!(
        quill_core::sync::identity::load_local_state(&db)
            .unwrap()
            .capture_state,
        quill_core::sync::identity::CaptureState::Inactive
    );
    assert!(quill_core::sync::capture::list_dirty_revisions(&db)
        .unwrap()
        .is_empty());
    let conn = db.conn.lock().unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM collections WHERE name = 'Unlinked MCP Shelf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
#[cfg(feature = "macos-sync-test-app")]
fn quill_mcp_sync_test_refuses_symlinked_database_and_storage_entries() {
    let sentinel_home = TempDir::new().unwrap();
    let _sentinel_conn = seed_db(sentinel_home.path());
    let sentinel_db =
        quill_core::paths::macos_app_data_dir(sentinel_home.path(), true).join("quill.db");

    let home = TempDir::new().unwrap();
    let app_data = quill_core::paths::macos_app_data_dir(home.path(), true);
    std::fs::create_dir_all(&app_data).unwrap();
    std::os::unix::fs::symlink(&sentinel_db, app_data.join("quill.db")).unwrap();

    let binary = mcp_binary();
    let out = Command::new(&binary)
        .arg("mcp")
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run quill-mcp against symlinked DB");

    assert!(!out.status.success(), "symlinked sync-test DB must fail closed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refused"),
        "expected refusal on stderr, got: {stderr}"
    );
    assert!(out.stdout.is_empty(), "stdout must stay clean");
}
