//! Comprehensive disposable-SQLite & simulated-provider tests for M5a
//! preview, migration baseline handoff, local-only copy-back, verified
//! rollback, fault boundaries, restart, and privacy guarantees (#370 M5a).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::db::Db;
use crate::sync::capture::load_replica_state;
use crate::sync::device::DeviceIdentity;
use crate::sync::format::{LibraryId, ObjectKey, ProtectionMode, Sha256Digest};
use crate::sync::identity::{load_local_state, CaptureState, INSTALL_TOKEN_FILE};
use crate::sync::publish::{
    disconnect_destination, load_active_destination, publish_cycle, BindingToken, DestinationKey,
    PublicationRuntimeMode, PutOutcome, SimulatedProvider, SyncObjectProvider,
};
use crate::sync::reconcile::{
    prune_local_writer_history, reconcile, PruneOutcome, ReconcileOptions, ReconcileTrigger,
};

use super::baseline::{
    build_migration_baseline, decode_migration_baseline, detect_subsequent_legacy_writes,
    load_migration_baselines,
};
use super::executor::{
    cancel_recovery_run, commit_recovery as commit_recovery_live, load_recovery_runs,
    resume_recovery, rollback_recovery_run, rollback_recovery_run_with_hook,
    AccountIdentityObserver, AvailableSpaceProvider, CancellationToken, CommitRecoveryReport,
    CopyFailureHook, DefaultSpaceProvider, FixedSpaceProvider, RecoveryBoundary,
    RecoveryBoundaryHook, RecoveryConfirmation, RollbackBoundary, SharedAccountObserver,
    StaticAccountObserver,
};
use super::inventory::{
    compute_local_db_fingerprint_on, inventory_legacy_source, inventory_local_library,
};
use super::legacy_source::{
    detect_local_evidence, hash_legacy_device_id, DirectoryLegacySource, LegacyBookImportPayload,
    LegacyBookRow, LegacyChatRow, LegacyCollectionBookRow, LegacyCollectionRow, LegacyEvent,
    LegacyEventBody, LegacyHighlightPayload, LegacyHighlightRow, LegacySnapshot,
    LegacySnapshotState, LegacySource, LegacyTombstoneRow, LegacyVocabRow, SimulatedLegacySource,
    LEGACY_EVENT_SCHEMA_VERSION, LEGACY_SETTINGS_FILE, LEGACY_SNAPSHOT_SCHEMA_VERSION,
};
use super::planner::{
    preview_recovery, ConflictDecisionChoice, ConflictKind, PreviewRequest, RecoveryBlocker,
    RecoveryScenario,
};
use super::{
    RecoveryDiagnostic, RecoveryError, RecoveryResult, RecoveryRunPhase, UnresolvedItem,
    RECOVERY_RUNS_REL_DIR,
};

#[allow(clippy::too_many_arguments)]
fn commit_recovery<P: SyncObjectProvider>(
    db: &Db,
    confirmation: &RecoveryConfirmation,
    legacy_source: Option<&dyn LegacySource>,
    provider: Option<&mut P>,
    cancel: &CancellationToken,
    space_provider: &dyn AvailableSpaceProvider,
    boundary_hook: Option<&mut RecoveryBoundaryHook<'_>>,
    copy_failure_hook: Option<&mut CopyFailureHook<'_>>,
) -> RecoveryResult<CommitRecoveryReport> {
    let obs = StaticAccountObserver(confirmation.request.observed_account_id.clone());
    let acct: Option<&dyn AccountIdentityObserver> =
        if confirmation.request.scenario.is_local_only() {
            None
        } else {
            Some(&obs)
        };
    commit_recovery_live(
        db,
        confirmation,
        legacy_source,
        provider,
        acct,
        cancel,
        space_provider,
        boundary_hook,
        copy_failure_hook,
    )
}

fn epub_bytes(tag: &str) -> Vec<u8> {
    super::fixtures::synthetic_epub_bytes(tag)
}

fn pdf_bytes(tag: &str) -> Vec<u8> {
    super::fixtures::synthetic_pdf_bytes(tag)
}

fn png_bytes(tag: &str) -> Vec<u8> {
    super::fixtures::synthetic_png_bytes(tag)
}

fn jpg_bytes(tag: &str) -> Vec<u8> {
    let hash = Sha256Digest::from_bytes(tag.as_bytes());
    let b = hash.as_bytes();
    let img = image::RgbImage::from_pixel(2, 2, image::Rgb([b[0], b[1], b[2]]));
    let mut cursor = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cursor, image::ImageFormat::Jpeg).unwrap();
    cursor.into_inner()
}

fn dest_key(account: &str, lib: &str) -> DestinationKey {
    DestinationKey::new("sim", account, LibraryId::parse(lib).unwrap()).unwrap()
}

fn new_db() -> (TempDir, Db) {
    let dir = TempDir::new().unwrap();
    let db = Db::init(dir.path()).unwrap();
    (dir, db)
}

fn write_device_json(dir: &Path, device_uuid: &str) {
    let id = DeviceIdentity {
        device_uuid: device_uuid.to_string(),
        created_at: 1_700_000_000_000,
    };
    fs::write(
        DeviceIdentity::path(dir),
        serde_json::to_vec_pretty(&id).unwrap(),
    )
    .unwrap();
}

fn write_icloud_setting(dir: &Path, enabled: bool, data_dir: Option<&str>) {
    let payload = serde_json::json!({
        "enabled": enabled,
        "data_dir": data_dir,
    });
    fs::write(
        dir.join(LEGACY_SETTINGS_FILE),
        serde_json::to_vec_pretty(&payload).unwrap(),
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn insert_book_row(
    db: &Db,
    id: &str,
    title: &str,
    author: &str,
    file_path: &str,
    format: &str,
    status: &str,
    progress: i32,
    cfi: Option<&str>,
    created_at: i64,
    updated_at: i64,
    updated_by_device: &str,
    cover_path: Option<&str>,
    cover_data: Option<&[u8]>,
) {
    db.with_tx(|tx| {
        tx.execute(
            "INSERT INTO books
             (id, title, author, description, cover_path, file_path, format, genre, pages,
              status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, NULL, NULL, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                id,
                title,
                author,
                cover_path,
                file_path,
                format,
                status,
                progress,
                cfi,
                created_at,
                updated_at,
                updated_by_device,
                cover_data,
            ],
        )?;
        Ok(())
    })
    .unwrap();
}

fn set_book_desc_genre(db: &Db, id: &str, description: Option<&str>, genre: Option<&str>) {
    db.with_tx(|tx| {
        tx.execute(
            "UPDATE books SET description = ?2, genre = ?3 WHERE id = ?1",
            params![id, description, genre],
        )?;
        Ok(())
    })
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn insert_highlight_row(
    db: &Db,
    id: &str,
    book_id: &str,
    cfi_range: &str,
    color: &str,
    note: Option<&str>,
    text_content: Option<&str>,
    created_at: i64,
    updated_at: i64,
    updated_by_device: &str,
) {
    db.with_tx(|tx| {
        tx.execute(
            "INSERT INTO highlights
             (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                book_id,
                cfi_range,
                color,
                note,
                text_content,
                created_at,
                updated_at,
                updated_by_device,
            ],
        )?;
        Ok(())
    })
    .unwrap();
}

fn insert_pending_event(db: &Db, outbox_id: &str, ts: i64, body: &LegacyEventBody) {
    db.with_tx(|tx| {
        tx.execute(
            "INSERT INTO _pending_publish (id, ts, body_json, created_at)
             VALUES (?1, ?2, ?3, ?2)",
            params![outbox_id, ts, serde_json::to_string(body).unwrap()],
        )?;
        Ok(())
    })
    .unwrap();
}

fn make_event(id: &str, ts: i64, device: &str, body: LegacyEventBody) -> LegacyEvent {
    LegacyEvent {
        id: id.to_string(),
        ts,
        device: device.to_string(),
        v: LEGACY_EVENT_SCHEMA_VERSION,
        body,
        extra: serde_json::Map::new(),
    }
}

fn db_fingerprint_now(db: &Db) -> Sha256Digest {
    let mut conn = db.reader();
    let tx = conn.transaction().unwrap();
    let fp = compute_local_db_fingerprint_on(&tx).unwrap();
    tx.commit().unwrap();
    fp
}

/// Build the signature legacy source:
/// - `book-dune`: EPUB at 80% (`dev-mac-a` @ ts=5000), plus `hl-shared`
/// - `book-deleted`: tombstoned at ts=4500 (`dev-mac-a`)
/// - `dev-mac-b` previously logged `book-dune` at 20% (ts=2000) and `book-deleted` import (ts=1500)
fn build_signature_legacy_source() -> (SimulatedLegacySource, Vec<u8>, Vec<u8>) {
    let dune_bytes = epub_bytes("dune-v1");
    let dune_cover = png_bytes("dune-cover");

    let mut src = SimulatedLegacySource::new("legacy-icloud-fixture");
    src.insert_bytes("books/book-dune.epub", dune_bytes.clone())
        .unwrap();
    src.insert_bytes("covers/book-dune.img", dune_cover.clone())
        .unwrap();

    let mut snap_a_state = LegacySnapshotState::default();
    snap_a_state.books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: Some("Arrakis".to_string()),
            cover_path: Some("covers/book-dune.img".to_string()),
            file_path: "books/book-dune.epub".to_string(),
            genre: Some("Sci-Fi".to_string()),
            pages: Some(412),
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 80,
            current_cfi: Some("epubcfi(/6/16!/4/2)".to_string()),
            created_at: 1_000,
            updated_at: 5_000,
            updated_by_device: "dev-mac-a".to_string(),
            cover_data: None,
        },
    );
    snap_a_state.highlights.insert(
        "hl-shared".to_string(),
        LegacyHighlightRow {
            book_id: "book-dune".to_string(),
            cfi_range: "epubcfi(/6/4!/2,/1:0,/1:12)".to_string(),
            color: "yellow".to_string(),
            note: Some("Fear is the mind-killer".to_string()),
            text_content: Some("I must not fear".to_string()),
            created_at: 2_500,
            updated_at: 2_500,
            updated_by_device: "dev-mac-a".to_string(),
        },
    );
    snap_a_state.tombstones.insert(
        "book".to_string(),
        vec![LegacyTombstoneRow {
            id: "book-deleted".to_string(),
            ts: 4_500,
        }],
    );

    let snap_a = LegacySnapshot {
        v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
        device: "dev-mac-a".to_string(),
        id: "01HYZX0000000000000000SNPA".to_string(),
        generated_at: 5_000,
        truncated_before: None,
        state: snap_a_state,
    };
    src.insert_snapshot("dev-mac-a", &snap_a).unwrap();

    src.insert_log_events(
        "dev-mac-b",
        &[
            make_event(
                "01HYZX0000000000000000EVB1",
                1_500,
                "dev-mac-b",
                LegacyEventBody::BookImport(LegacyBookImportPayload {
                    id: "book-deleted".to_string(),
                    title: "Temporary Draft".to_string(),
                    author: "Someone".to_string(),
                    description: None,
                    cover_path: None,
                    file_path: "books/book-deleted.epub".to_string(),
                    format: "epub".to_string(),
                    genre: None,
                    pages: None,
                }),
            ),
            make_event(
                "01HYZX0000000000000000EVB2",
                2_000,
                "dev-mac-b",
                LegacyEventBody::BookProgressSet {
                    book: "book-dune".to_string(),
                    progress: 20,
                    cfi: Some("epubcfi(/6/4!/2)".to_string()),
                },
            ),
        ],
    )
    .unwrap();

    (src, dune_bytes, dune_cover)
}

// -----------------------------------------------------------------------------
// 1. Migration 018, populated schema-17 upgrade, and dormant defaults
// -----------------------------------------------------------------------------

#[test]
fn migration_018_upgrades_populated_v17_preserving_data_and_stays_inert() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("quill.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=OFF;")
            .unwrap();
        Db::run_migrations_up_to(&conn, 17).unwrap();
        conn.execute(
            "INSERT INTO books
             (id, title, author, file_path, format, status, progress, created_at, updated_at, updated_by_device, cover_data)
             VALUES ('b1', 'Populated', 'Author', 'books/b1.epub', 'epub', 'reading', 33, 1000, 1000, 'dev-1', ?1)",
            params![png_bytes("v17")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _tombstones (entity, id, ts) VALUES ('book', 'old-dead', 900)",
            [],
        )
        .unwrap();
    }

    {
        let ro = Db::open_readonly(&db_path).unwrap();
        let err = detect_local_evidence(&ro).unwrap_err();
        assert!(matches!(
            err,
            RecoveryError::SchemaNotReady {
                actual: 17,
                expected: 18
            }
        ));
    }

    let db = Db::init(dir.path()).unwrap();
    assert_eq!(db.schema_version(), 18);
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
    assert!(load_active_destination(&db).unwrap().is_none());
    assert!(load_recovery_runs(&db).unwrap().is_empty());
    assert!(load_migration_baselines(&db).unwrap().is_empty());

    let (title, cover): (String, Vec<u8>) = db
        .reader()
        .query_row(
            "SELECT title, cover_data FROM books WHERE id = 'b1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(title, "Populated");
    assert_eq!(cover, png_bytes("v17"));
}

#[test]
fn production_runtime_rejects_draft_mode_fail_closed() {
    let (_dir, db) = new_db();
    let prov = SimulatedProvider::new();
    let req = PreviewRequest {
        scenario: RecoveryScenario::EmptyDestination,
        destination: Some(dest_key("acct-1", "lib-prod-check")),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let err = preview_recovery(&db, &req, None, Some(&prov)).unwrap_err();
    assert!(matches!(err, RecoveryError::Publish(_)));
    assert_eq!(prov.metrics().total_requests(), 0);
}

// -----------------------------------------------------------------------------
// 2. Local detection without provider access or reading arbitrary legacy paths
// -----------------------------------------------------------------------------

#[test]
fn local_detection_inspects_settings_and_missing_books_without_touching_recorded_path() {
    let (dir, db) = new_db();
    write_device_json(dir.path(), "dev-local-1");
    let forbidden_path = "/nonexistent/untrusted/icloud/path/that/must/never/be/accessed";
    write_icloud_setting(dir.path(), true, Some(forbidden_path));

    fs::write(dir.path().join("books/b-local.epub"), epub_bytes("local")).unwrap();
    insert_book_row(
        &db,
        "b-local",
        "Local Book",
        "Author",
        "books/b-local.epub",
        "epub",
        "reading",
        10,
        None,
        1_000,
        1_000,
        "dev-local-1",
        None,
        None,
    );
    insert_book_row(
        &db,
        "b-remote-only",
        "Remote Only PDF",
        "Author",
        "books/b-remote-only.pdf",
        "pdf",
        "unread",
        0,
        None,
        1_000,
        1_000,
        "dev-local-1",
        Some("covers/b-remote-only.img"),
        None,
    );
    insert_pending_event(
        &db,
        "out-1",
        1_500,
        &LegacyEventBody::HighlightDelete {
            id: "hl-old".to_string(),
        },
    );

    let evidence = detect_local_evidence(&db).unwrap();
    assert!(evidence.has_legacy_icloud_setting);
    assert!(evidence.legacy_icloud_setting_enabled);
    assert!(evidence.legacy_icloud_setting_has_recorded_dir);
    assert!(!evidence.legacy_icloud_setting_malformed);
    assert!(evidence.has_device_identity);
    assert_eq!(
        evidence.local_device_id_hash.as_deref(),
        Some(hash_legacy_device_id("dev-local-1").as_prefixed_str().as_str())
    );
    assert_eq!(evidence.total_local_books, 2);
    assert_eq!(evidence.readable_local_books, 1);
    assert_eq!(evidence.missing_local_book_ids, vec!["b-remote-only"]);
    assert_eq!(evidence.missing_cover_book_ids, vec!["b-remote-only"]);
    assert_eq!(evidence.legacy_pending_publish_rows, 1);
    assert!(evidence.needs_recovery_attention);

    let json = serde_json::to_string(&evidence).unwrap();
    assert!(!json.contains(forbidden_path));
    assert!(!json.contains("dev-local-1"));
}

// -----------------------------------------------------------------------------
// 3. EmptyDestination + clean JoinExistingV2 (empty & populated local libraries)
// -----------------------------------------------------------------------------

#[test]
fn empty_destination_and_populated_non_legacy_join_round_trip() {
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-clean", "lib-clean-v2");
    let cancel = CancellationToken::new();

    // Device 1: populated local library -> EmptyDestination
    let (dir1, db1) = new_db();
    let book1_bytes = epub_bytes("clean-1");
    let book1_cover = png_bytes("clean-cov-1");
    fs::write(dir1.path().join("books/b1.epub"), &book1_bytes).unwrap();
    insert_book_row(
        &db1,
        "b1",
        "Clean Book 1",
        "Author 1",
        "books/b1.epub",
        "epub",
        "reading",
        55,
        Some("epubcfi(/6/10!)"),
        1_000,
        1_000,
        "migration",
        None,
        Some(&book1_cover),
    );

    let req1 = PreviewRequest {
        scenario: RecoveryScenario::EmptyDestination,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-clean".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev1 = preview_recovery(&db1, &req1, None, Some(&provider)).unwrap();
    assert!(prev1.can_commit);
    assert_eq!(prev1.books_to_upload_from_local, vec!["b1"]);
    assert!(!prev1.will_publish_new_baseline);
    assert!(provider.ops().is_empty());

    // Refuse commit when `publish_approved == false`.
    let unapproved = commit_recovery(
        &db1,
        &RecoveryConfirmation {
            request: req1.clone(),
            expected_preview_fingerprint: prev1.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(5_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(unapproved, RecoveryError::PublishNotApproved));

    let com1 = commit_recovery(
        &db1,
        &RecoveryConfirmation {
            request: req1.clone(),
            expected_preview_fingerprint: prev1.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(5_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let res1 = resume_recovery(
        &db1,
        &com1.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-clean"),
        Some(5_100),
    )
    .unwrap();
    assert_eq!(res1.final_phase, RecoveryRunPhase::Completed);

    // Device 2: trying `EmptyDestination` on non-empty library MUST block!
    let (dir2, db2) = new_db();
    let book2_bytes = pdf_bytes("clean-2");
    fs::write(dir2.path().join("books/b2.pdf"), &book2_bytes).unwrap();
    insert_book_row(
        &db2,
        "b2",
        "Local PDF 2",
        "Author 2",
        "books/b2.pdf",
        "pdf",
        "unread",
        0,
        None,
        2_000,
        2_000,
        "migration",
        None,
        None,
    );
    let empty_err_prev = preview_recovery(&db2, &req1, None, Some(&provider)).unwrap();
    assert!(!empty_err_prev.can_commit);
    assert!(empty_err_prev
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::DestinationNotEmpty { .. })));

    // Device 2 uses `JoinExistingV2`: previews b1 from remote + b2 from local!
    let req2 = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-clean".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev2 = preview_recovery(&db2, &req2, None, Some(&provider)).unwrap();
    assert!(prev2.can_commit);
    assert_eq!(prev2.books_to_add_locally, vec!["b1"]);
    assert_eq!(prev2.books_to_upload_from_local, vec!["b2"]);

    let com2 = commit_recovery(
        &db2,
        &RecoveryConfirmation {
            request: req2,
            expected_preview_fingerprint: prev2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(6_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let res2 = resume_recovery(
        &db2,
        &com2.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-clean"),
        Some(6_100),
    )
    .unwrap();
    assert_eq!(res2.final_phase, RecoveryRunPhase::Completed);

    // Device 2 downloaded & verified b1's EPUB + cover from v2 provider while keeping b2!
    assert_eq!(fs::read(dir2.path().join("books/b1.epub")).unwrap(), book1_bytes);
    assert_eq!(fs::read(dir2.path().join("books/b2.pdf")).unwrap(), book2_bytes);
    let d2_cov: Vec<u8> = db2
        .reader()
        .query_row("SELECT cover_data FROM books WHERE id = 'b1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(d2_cov, book1_cover);
}

// -----------------------------------------------------------------------------
// 4. Signature case: 80% migrated vs stale 20% device + deleted book +
//    1 unpublished offline highlight + zero-shared-state handoff + repeat join
// -----------------------------------------------------------------------------

#[test]
fn signature_80_vs_stale_20_deleted_book_offline_highlight_and_repeat_join() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let legacy_fp_before = legacy_src.original_fingerprint();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-alice", "lib-main");

    // --- Device A (first migrator) ---
    let (dir_a, db_a) = new_db();
    write_device_json(dir_a.path(), "dev-mac-a");
    write_icloud_setting(dir_a.path(), true, Some("/ignored/legacy/path"));
    insert_book_row(
        &db_a,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        80,
        Some("epubcfi(/6/16!/4/2)"),
        1_000,
        5_000,
        "dev-mac-a",
        Some("covers/book-dune.img"),
        None,
    );
    set_book_desc_genre(&db_a, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_highlight_row(
        &db_a,
        "hl-shared",
        "book-dune",
        "epubcfi(/6/4!/2,/1:0,/1:12)",
        "yellow",
        Some("Fear is the mind-killer"),
        Some("I must not fear"),
        2_500,
        2_500,
        "dev-mac-a",
    );

    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-alice".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // Preview must be 100% read-only!
    let db_a_fp_before = db_fingerprint_now(&db_a);
    let preview_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    assert!(preview_a.can_commit, "preview_a blockers: {:?}", preview_a.blockers);
    assert!(preview_a.will_publish_new_baseline);
    assert!(preview_a.established_or_joined_baseline_id.is_some());
    assert_eq!(db_fingerprint_now(&db_a), db_a_fp_before);
    assert_eq!(load_local_state(&db_a).unwrap().capture_state, CaptureState::Inactive);
    assert!(load_active_destination(&db_a).unwrap().is_none());
    assert!(provider.ops().is_empty());
    assert_eq!(provider.metrics().put_requests, 0);
    assert_eq!(legacy_src.original_fingerprint(), legacy_fp_before);

    // Commit Device A migration!
    let cancel = CancellationToken::new();
    let commit_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a.clone(),
            expected_preview_fingerprint: preview_a.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(10_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert!(commit_a.awaiting_remote_confirmation);
    assert_eq!(commit_a.phase, RecoveryRunPhase::Publishing);

    provider.confirm_all_staged().unwrap();
    let resume_a = resume_recovery(
        &db_a,
        &commit_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-alice"),
        Some(10_100),
    )
    .unwrap();
    assert_eq!(resume_a.final_phase, RecoveryRunPhase::Completed);
    assert!(resume_a.baseline_confirmed);

    assert_eq!(fs::read(dir_a.path().join("books/book-dune.epub")).unwrap(), dune_bytes);
    let a_cover: Vec<u8> = db_a
        .reader()
        .query_row("SELECT cover_data FROM books WHERE id = 'book-dune'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(a_cover, dune_cover);
    assert_eq!(legacy_src.original_fingerprint(), legacy_fp_before);

    // --- Device B (separate replica, ZERO shared local state!) ---
    let (dir_b, db_b) = new_db();
    write_device_json(dir_b.path(), "dev-mac-b");
    write_icloud_setting(dir_b.path(), true, Some("/ignored/other/path"));
    fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    let deleted_bytes = epub_bytes("temporary-draft");
    fs::write(dir_b.path().join("books/book-deleted.epub"), &deleted_bytes).unwrap();

    insert_book_row(
        &db_b,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        20,
        Some("epubcfi(/6/4!/2)"),
        1_000,
        2_000,
        "dev-mac-b",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_book_row(
        &db_b,
        "book-deleted",
        "Temporary Draft",
        "Someone",
        "books/book-deleted.epub",
        "epub",
        "unread",
        0,
        None,
        1_500,
        1_500,
        "dev-mac-b",
        None,
        None,
    );
    insert_highlight_row(
        &db_b,
        "hl-shared",
        "book-dune",
        "epubcfi(/6/4!/2,/1:0,/1:12)",
        "yellow",
        Some("Fear is the mind-killer"),
        Some("I must not fear"),
        2_500,
        2_500,
        "dev-mac-a",
    );
    insert_highlight_row(
        &db_b,
        "hl-offline-b",
        "book-dune",
        "epubcfi(/6/6!/4,/1:0,/1:15)",
        "blue",
        Some("Offline insight on Device B"),
        Some("The spice must flow"),
        6_000,
        6_000,
        "dev-mac-b",
    );
    insert_pending_event(
        &db_b,
        "outbox-b-1",
        6_000,
        &LegacyEventBody::HighlightAdd(LegacyHighlightPayload {
            id: "hl-offline-b".to_string(),
            book_id: "book-dune".to_string(),
            cfi_range: "epubcfi(/6/6!/4,/1:0,/1:15)".to_string(),
            color: "blue".to_string(),
            note: Some("Offline insight on Device B".to_string()),
            text_content: Some("The spice must flow".to_string()),
        }),
    );

    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-alice".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(preview_b.can_commit, "preview_b blockers: {:?}", preview_b.blockers);
    assert!(!preview_b.will_publish_new_baseline);
    assert_eq!(
        preview_b.established_or_joined_baseline_id,
        preview_a.established_or_joined_baseline_id
    );
    assert_eq!(preview_b.counts.stale_local_rows_covered_by_baseline, 1);
    assert_eq!(preview_b.suppressed_deleted_book_ids, vec!["book-deleted"]);
    assert_eq!(preview_b.counts.proven_local_unpublished_edits, 1);
    assert_eq!(preview_b.proven_local_edits[0].entity_id, "hl-offline-b");
    assert_eq!(preview_b.counts.conflicts_requiring_decision, 0);

    let commit_b = commit_recovery(
        &db_b,
        &RecoveryConfirmation {
            request: req_b.clone(),
            expected_preview_fingerprint: preview_b.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(11_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let resume_b = resume_recovery(
        &db_b,
        &commit_b.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-alice"),
        Some(11_100),
    )
    .unwrap();
    assert_eq!(resume_b.final_phase, RecoveryRunPhase::Completed);

    // Reconcile Device A to receive Device B's highlight!
    let token_a = commit_a.binding_token.clone().unwrap();
    let rec_a = reconcile(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-alice".to_string()),
            now_ms: Some(12_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rec_a.verified_complete);

    for (label, db) in [("Device A", &db_a), ("Device B", &db_b)] {
        let books: Vec<(String, String, i32, Option<String>)> = {
            let conn = db.reader();
            let mut stmt = conn
                .prepare("SELECT id, status, progress, current_cfi FROM books ORDER BY id ASC")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            books,
            vec![(
                "book-dune".to_string(),
                "reading".to_string(),
                80,
                Some("epubcfi(/6/16!/4/2)".to_string())
            )],
            "{label}: expected 80% on book-dune and NO resurrection of book-deleted"
        );

        let highlights: Vec<(String, String, Option<String>)> = {
            let conn = db.reader();
            let mut stmt = conn
                .prepare("SELECT id, color, note FROM highlights ORDER BY id ASC")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            highlights,
            vec![
                (
                    "hl-offline-b".to_string(),
                    "blue".to_string(),
                    Some("Offline insight on Device B".to_string())
                ),
                (
                    "hl-shared".to_string(),
                    "yellow".to_string(),
                    Some("Fear is the mind-killer".to_string())
                ),
            ],
            "{label}: expected shared highlight + exactly one new offline highlight"
        );

        let state = load_replica_state(db).unwrap();
        let rs_proj = state.project().reading_states.get("book-dune").unwrap().clone();
        assert!(!rs_proj.has_conflict, "{label}: stale 20% must not create conflict");
        assert_eq!(rs_proj.projected.unwrap().progress, 80);
        assert_eq!(
            state.reading_states["book-dune"].position.candidates().len(),
            1,
            "{label}: must hold only baseline candidate for reading_state"
        );
    }

    assert_eq!(
        load_replica_state(&db_a).unwrap(),
        load_replica_state(&db_b).unwrap()
    );
    assert!(!dir_b.path().join("books/book-deleted.epub").exists());
    assert_eq!(legacy_src.original_fingerprint(), legacy_fp_before);

    // --- Repeat join on Device B: idempotent, zero new counters, zero PUTs! ---
    let b_counter_before = load_local_state(&db_b).unwrap().counter;
    provider.reset_metrics();
    let repeat_preview = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(repeat_preview.can_commit);
    assert!(repeat_preview.already_migrated_repeat_join);
    assert_eq!(repeat_preview.counts.proven_local_unpublished_edits, 0);
    assert_eq!(repeat_preview.counts.stale_local_rows_covered_by_baseline, 0);
    assert!(repeat_preview.suppressed_deleted_book_ids.is_empty());

    let repeat_commit = commit_recovery(
        &db_b,
        &RecoveryConfirmation {
            request: req_b,
            expected_preview_fingerprint: repeat_preview.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(13_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(repeat_commit.phase, RecoveryRunPhase::Completed);
    assert_eq!(load_local_state(&db_b).unwrap().counter, b_counter_before);
    assert_eq!(provider.metrics().put_requests, 0);
    assert_eq!(legacy_src.original_fingerprint(), legacy_fp_before);
}

// -----------------------------------------------------------------------------
// 5. Upgraded Mac with remote-only EPUB + PDF, local-only copy-back, and
//    legacy plus post-M1 edits (plus row-level updated_at protection)
// -----------------------------------------------------------------------------

#[test]
fn upgraded_mac_remote_only_epub_pdf_local_copy_back_and_post_m1_edits() {
    let legacy_dir = TempDir::new().unwrap();
    fs::create_dir_all(legacy_dir.path().join("logs")).unwrap();
    fs::create_dir_all(legacy_dir.path().join("books")).unwrap();
    fs::create_dir_all(legacy_dir.path().join("covers")).unwrap();

    let epub = epub_bytes("remote-epub");
    let pdf = pdf_bytes("remote-pdf");
    let epub_cov = png_bytes("remote-epub-cov");
    let pdf_cov = jpg_bytes("remote-pdf-cov");

    fs::write(legacy_dir.path().join("books/b-epub.epub"), &epub).unwrap();
    fs::write(legacy_dir.path().join("books/b-pdf.pdf"), &pdf).unwrap();
    fs::write(legacy_dir.path().join("covers/b-epub.img"), &epub_cov).unwrap();
    fs::write(legacy_dir.path().join("covers/b-pdf.img"), &pdf_cov).unwrap();

    let mut state = LegacySnapshotState::default();
    state.books.insert(
        "b-epub".to_string(),
        LegacyBookRow {
            title: "Original Legacy Title".to_string(),
            author: "Author E".to_string(),
            description: None,
            cover_path: Some("covers/b-epub.img".to_string()),
            file_path: "books/b-epub.epub".to_string(),
            genre: None,
            pages: Some(200),
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 45,
            current_cfi: Some("epubcfi(/6/8!)".to_string()),
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-mac".to_string(),
            cover_data: None,
        },
    );
    state.books.insert(
        "b-pdf".to_string(),
        LegacyBookRow {
            title: "Research Paper".to_string(),
            author: "Author P".to_string(),
            description: None,
            cover_path: Some("covers/b-pdf.img".to_string()),
            file_path: "books/b-pdf.pdf".to_string(),
            genre: Some("CS".to_string()),
            pages: Some(12),
            format: "pdf".to_string(),
            status: "reading".to_string(),
            progress: 50,
            current_cfi: Some("pdf:v1:p6".to_string()),
            created_at: 1_100,
            updated_at: 2_100,
            updated_by_device: "dev-mac".to_string(),
            cover_data: None,
        },
    );
    let snap = LegacySnapshot {
        v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
        device: "dev-mac".to_string(),
        id: "01HYZX0000000000000000SNPM".to_string(),
        generated_at: 2_200,
        truncated_before: None,
        state,
    };
    fs::write(
        legacy_dir.path().join("logs/dev-mac.snapshot.json"),
        serde_json::to_vec(&snap).unwrap(),
    )
    .unwrap();

    let dir_source = DirectoryLegacySource::new(legacy_dir.path().to_path_buf(), "fixture-dir");
    let orig_tree_hash = dir_source.original_tree_digest().unwrap();

    let (local_dir, db) = new_db();
    write_device_json(local_dir.path(), "dev-mac");
    write_icloud_setting(local_dir.path(), true, Some("/must/never/read/this"));
    insert_book_row(
        &db,
        "b-epub",
        "Edited After M1 Title",
        "Author E",
        "books/b-epub.epub",
        "epub",
        "reading",
        45,
        Some("epubcfi(/6/8!)"),
        1_000,
        9_000,
        "dev-mac",
        Some("covers/b-epub.img"),
        None,
    );
    insert_highlight_row(
        &db,
        "hl-post-m1",
        "b-epub",
        "epubcfi(/6/8!/2,/1:0,/1:8)",
        "green",
        Some("Post-M1 note"),
        Some("Passage"),
        9_500,
        9_500,
        "migration",
    );

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    let preview = preview_recovery::<SimulatedProvider>(&db, &req, Some(&dir_source), None).unwrap();
    assert!(preview.can_commit, "blockers: {:?}", preview.blockers);
    assert!(!preview.will_publish_new_baseline);
    assert_eq!(preview.books_to_add_locally, vec!["b-pdf"]);
    assert!(preview
        .proven_local_edits
        .iter()
        .any(|e| e.entity_id == "b-epub" && e.field.as_deref() == Some("title")));
    assert!(preview
        .proven_local_edits
        .iter()
        .any(|e| e.entity_id == "hl-post-m1"));

    let cancel = CancellationToken::new();
    let bad = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: preview.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(15_000),
        },
        Some(&dir_source),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    );
    assert!(matches!(bad, Err(RecoveryError::PublishForbiddenForLocalOnly)));

    let report = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: preview.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(15_000),
        },
        Some(&dir_source),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(report.phase, RecoveryRunPhase::Completed);
    assert!(report.binding_token.is_none());
    assert!(report.publish_outcome.is_none());
    assert_eq!(report.books_staged_locally, 2);
    assert_eq!(report.covers_staged_locally, 2);

    assert_eq!(fs::read(local_dir.path().join("books/b-epub.epub")).unwrap(), epub);
    assert_eq!(fs::read(local_dir.path().join("books/b-pdf.pdf")).unwrap(), pdf);
    let (epub_title, epub_cov_db): (String, Vec<u8>) = db
        .reader()
        .query_row("SELECT title, cover_data FROM books WHERE id = 'b-epub'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(epub_title, "Edited After M1 Title");
    assert_eq!(epub_cov_db, epub_cov);

    let (pdf_cfi, pdf_cov_db): (Option<String>, Vec<u8>) = db
        .reader()
        .query_row(
            "SELECT current_cfi, cover_data FROM books WHERE id = 'b-pdf'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pdf_cfi.as_deref(), Some("pdf:v1:p6"));
    assert_eq!(pdf_cov_db, pdf_cov);

    let hl_note: String = db
        .reader()
        .query_row("SELECT note FROM highlights WHERE id = 'hl-post-m1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(hl_note, "Post-M1 note");

    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
    assert!(load_active_destination(&db).unwrap().is_none());
    let dirty_count: i64 = db
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dirty_count, 0);
    assert_eq!(dir_source.original_tree_digest().unwrap(), orig_tree_hash);
}

#[test]
fn post_m1_title_edit_bumping_updated_at_does_not_silently_overwrite_other_device_progress() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let (local_dir, db) = new_db();
    write_device_json(local_dir.path(), "dev-mac-b");
    // Device B edited title after M1 (bumping updated_at=9000 > 5000) while
    // still carrying stale progress=40 vs dev-mac-a's legacy progress=80!
    insert_book_row(
        &db,
        "book-dune",
        "Dune (Post-M1 Title)",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        40,
        Some("epubcfi(/6/8!)"),
        1_000,
        9_000,
        "dev-mac-b",
        Some("covers/book-dune.img"),
        None,
    );
    set_book_desc_genre(&db, "book-dune", Some("Arrakis"), Some("Sci-Fi"));

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    assert!(
        preview
            .conflicts
            .iter()
            .any(|c| c.conflict_id == "book:book-dune:reading_state" && c.requires_decision),
        "must surface reading_state conflict instead of silently overwriting 80% with 40%"
    );
    assert!(
        preview
            .conflicts
            .iter()
            .any(|c| c.conflict_id == "book:book-dune:title" && c.requires_decision),
        "cross-device post-M1 updated_at bump without outbox must not silently overwrite another device's title"
    );
}

// -----------------------------------------------------------------------------
// 6. Evicted/delayed book, missing book, truncated log, incompatible IDs/format
// -----------------------------------------------------------------------------

#[test]
fn evicted_delayed_book_stays_unresolved_until_materialized_then_succeeds() {
    let legacy_dir = TempDir::new().unwrap();
    fs::create_dir_all(legacy_dir.path().join("logs")).unwrap();
    fs::create_dir_all(legacy_dir.path().join("books")).unwrap();
    fs::write(
        legacy_dir.path().join("books/.b-delayed.epub.icloud"),
        b"icloud-placeholder",
    )
    .unwrap();

    let mut st = LegacySnapshotState::default();
    st.books.insert(
        "b-delayed".to_string(),
        LegacyBookRow {
            title: "Delayed Book".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/b-delayed.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 30,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    fs::write(
        legacy_dir.path().join("logs/dev-a.snapshot.json"),
        serde_json::to_vec(&LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            device: "dev-a".to_string(),
            id: "01HYZX0000000000000000DEL1".to_string(),
            generated_at: 2_000,
            truncated_before: None,
            state: st,
        })
        .unwrap(),
    )
    .unwrap();

    let src = DirectoryLegacySource::new(legacy_dir.path().to_path_buf(), "delayed-dir");
    let (local_dir, db) = new_db();
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    let p1 = preview_recovery::<SimulatedProvider>(&db, &req, Some(&src), None).unwrap();
    assert!(!p1.can_commit);
    assert!(p1
        .unresolved
        .iter()
        .any(|u| matches!(u, UnresolvedItem::EvictedBookOriginal { book_id } if book_id == "b-delayed")));
    assert!(p1.suppressed_deleted_book_ids.is_empty());

    let real_bytes = epub_bytes("delayed-now-ready");
    fs::remove_file(legacy_dir.path().join("books/.b-delayed.epub.icloud")).unwrap();
    fs::write(legacy_dir.path().join("books/b-delayed.epub"), &real_bytes).unwrap();

    let p2 = preview_recovery::<SimulatedProvider>(&db, &req, Some(&src), None).unwrap();
    assert!(p2.can_commit);
    let cancel = CancellationToken::new();
    let report = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: p2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(20_000),
        },
        Some(&src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(report.phase, RecoveryRunPhase::Completed);
    assert_eq!(
        fs::read(local_dir.path().join("books/b-delayed.epub")).unwrap(),
        real_bytes
    );
}

#[test]
fn truncated_log_incompatible_ids_and_sqlite_header_blob_fail_closed_with_diagnostics() {
    let (_dir, db) = new_db();
    let mut src = SimulatedLegacySource::new("corrupt-legacy");

    src.insert_bytes(
        "logs/dev-a.jsonl",
        b"{\"id\":\"01HYZX\",\"ts\":1000,\"device\":\"dev-a\",\"v\":1,\"type\":\"book.delete\",\"payload\":".to_vec(),
    )
    .unwrap();

    let mut st = LegacySnapshotState::default();
    st.books.insert(
        "bad id with spaces!".to_string(),
        LegacyBookRow {
            title: "Bad ID".to_string(),
            author: "A".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/bad.mobi".to_string(),
            genre: None,
            pages: None,
            format: "mobi".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 100,
            updated_at: 100,
            updated_by_device: "dev-b".to_string(),
            cover_data: None,
        },
    );
    st.books.insert(
        "sqlite-disguised".to_string(),
        LegacyBookRow {
            title: "Fake Book".to_string(),
            author: "A".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/sqlite-disguised.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 100,
            updated_at: 100,
            updated_by_device: "dev-b".to_string(),
            cover_data: None,
        },
    );
    src.insert_snapshot(
        "dev-b",
        &LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            device: "dev-b".to_string(),
            id: "01HYZX0000000000000000BAD1".to_string(),
            generated_at: 200,
            truncated_before: None,
            state: st,
        },
    )
    .unwrap();
    src.insert_bytes(
        "books/sqlite-disguised.epub",
        b"SQLite format 3\0fake-db-bytes-must-reject".to_vec(),
    )
    .unwrap();

    let inv = inventory_legacy_source(&src).unwrap();
    assert!(inv.has_blocking_metadata_uncertainty());
    assert!(inv
        .unresolved
        .iter()
        .any(|u| matches!(u, UnresolvedItem::MalformedLegacyLogLine { .. })));
    assert!(inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::IncompatibleEntityId { raw_id, .. } if raw_id == "bad id with spaces!"
    )));
    assert!(inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::UnsupportedBookFormat { format, .. } if format == "mobi"
    )));
    assert!(inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::InvalidAssetPayload { book_id, .. } if book_id == "sqlite-disguised"
    )));

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview = preview_recovery::<SimulatedProvider>(&db, &req, Some(&src), None).unwrap();
    assert!(!preview.can_commit);
    assert!(!preview.blockers.is_empty());
}

// -----------------------------------------------------------------------------
// 7. Privacy audit: zero raw device IDs, local paths, tokens, settings, secrets
// -----------------------------------------------------------------------------

#[test]
fn portable_baseline_and_wire_objects_exclude_secrets_paths_settings_and_device_ids() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-privacy", "lib-privacy");

    let (dir, db) = new_db();
    let raw_dev_uuid = "dev-mac-a";
    let secret_icloud_path =
        "/Users/jason/Library/Mobile Documents/iCloud~com~wycstudios~quill/Documents";
    write_device_json(dir.path(), raw_dev_uuid);
    write_icloud_setting(dir.path(), true, Some(secret_icloud_path));
    db.with_tx(|tx| {
        tx.execute(
            "INSERT INTO settings (key, value) VALUES ('openai_api_key', 'sk-super-secret-token-9999')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let install_token = fs::read_to_string(dir.path().join(INSTALL_TOKEN_FILE))
        .unwrap()
        .trim()
        .to_string();

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-privacy".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
    let cancel = CancellationToken::new();
    let commit = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: preview.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(30_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let _ = resume_recovery(
        &db,
        &commit.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-privacy"),
        Some(30_100),
    )
    .unwrap();

    let forbidden_substrings = [
        raw_dev_uuid,
        "dev-mac-b",
        secret_icloud_path,
        "sk-super-secret-token-9999",
        &install_token,
        "books/book-dune.epub",
        "covers/book-dune.img",
        "SQLite format 3",
    ];
    for key in provider.confirmed_keys() {
        let bytes = provider.get(&key).unwrap();
        let lossy = String::from_utf8_lossy(&bytes);
        for forbidden in &forbidden_substrings {
            assert!(
                !lossy.contains(forbidden),
                "portable object {key} leaked forbidden local/private string {forbidden:?}"
            );
        }
    }
}

// -----------------------------------------------------------------------------
// 8. Missing/delayed baseline, interrupted & competing first migrations,
//    subsequent legacy writes, sibling libraries, and pruning immunity
// -----------------------------------------------------------------------------

#[test]
fn interrupted_and_competing_first_migrations_are_idempotent_or_fail_closed() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-race", "lib-race");

    // 1. Two independent builders on the EXACT same legacy inventory produce
    //    byte-identical reproducible baselines & keys (idempotent race!).
    let inv = inventory_legacy_source(&legacy_src).unwrap();
    let enc1 = build_migration_baseline(
        &dest.library_id,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &inv.library,
        &inv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    let enc2 = build_migration_baseline(
        &dest.library_id,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &inv.library,
        &inv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(enc1.object_key, enc2.object_key);
    assert_eq!(enc1.bytes, enc2.bytes);
    assert_eq!(enc1.baseline.baseline_writer_id, enc2.baseline.baseline_writer_id);

    // Simulate interrupted first migration: baseline confirmed remotely, ZERO
    // writer manifests published yet!
    provider
        .inject_remote_object(enc1.object_key.clone(), enc1.bytes.clone())
        .unwrap();
    // Re-putting identical bytes is idempotent (`AlreadyConfirmed`)!
    assert!(matches!(
        provider.put_immutable(&enc2.object_key, &enc2.bytes).unwrap(),
        PutOutcome::AlreadyConfirmed { .. }
    ));

    // A second device attempting `JoinExistingV2` while writer gen 1 hasn't
    // landed sees `IncompleteRemoteMigration` instead of treating stale local as new!
    let (_dir_b, db_b) = new_db();
    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-race".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(!prev_b.can_commit);
    assert!(prev_b
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::IncompleteRemoteMigration { .. })));
}

#[test]
fn missing_delayed_competing_baselines_subsequent_writes_and_pruning_immunity() {
    let (mut legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-auth");

    let sibling_lib = LibraryId::parse("lib-sibling").unwrap();
    let sibling_blob = ObjectKey::blob(sibling_lib.clone(), Sha256Digest::from_bytes(b"sibling"));
    provider
        .inject_remote_object(sibling_blob.clone(), b"sibling".to_vec())
        .unwrap();

    let (_dir_a, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    // While another v2 library exists, preview & commit MUST block fail-closed!
    let prev_a_blocked = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    assert_eq!(prev_a_blocked.discovered_sibling_libraries, vec![sibling_lib]);
    assert!(!prev_a_blocked.can_commit);
    assert!(prev_a_blocked
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::SiblingLibrariesDetected { .. })));
    let cancel_blocked = CancellationToken::new();
    let err_sib = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a.clone(),
            expected_preview_fingerprint: prev_a_blocked.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(39_900),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel_blocked,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .expect_err("ambiguous sibling library must block commit_recovery even with explicit destination");
    assert!(matches!(err_sib, RecoveryError::Blocked { .. }));

    // Clear the sibling before exercising baseline-hiding, subsequent legacy
    // writes, and pruning immunity for the single destination.
    assert!(provider.delete(&sibling_blob).unwrap());
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    assert!(prev_a.discovered_sibling_libraries.is_empty());
    assert!(prev_a.can_commit);

    let cancel = CancellationToken::new();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(40_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    let baseline_key = com_a.baseline_object_key.clone().unwrap();
    provider.confirm_all_staged().unwrap();
    let _ = resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(40_100),
    )
    .unwrap();

    // (a) Hide the baseline object -> Device B MUST NOT treat stale legacy library as new!
    provider.hide_key(baseline_key.clone());
    let (dir_b, db_b) = new_db();
    write_device_json(dir_b.path(), "dev-mac-b");
    fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db_b,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        20,
        Some("epubcfi(/6/4!/2)"),
        1_000,
        2_000,
        "dev-mac-b",
        None,
        Some(&dune_cover),
    );
    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let hidden_preview = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(!hidden_preview.can_commit);
    assert!(hidden_preview
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::MissingOrDelayedBaseline { .. })));

    provider.reveal_key(&baseline_key);
    let revealed_preview = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(revealed_preview.can_commit);

    // (b) Subsequent legacy write by an un-upgraded legacy client is detected!
    legacy_src
        .append_log_events(
            "dev-old-iphone",
            &[make_event(
                "01HYZX0000000000000000IOS1",
                9_000,
                "dev-old-iphone",
                LegacyEventBody::BookProgressSet {
                    book: "book-dune".to_string(),
                    progress: 85,
                    cfi: Some("epubcfi(/6/18!)".to_string()),
                },
            )],
        )
        .unwrap();
    let stored_baselines = load_migration_baselines(&db_a).unwrap();
    assert_eq!(stored_baselines.len(), 1);
    let fresh_legacy_inv = inventory_legacy_source(&legacy_src).unwrap();
    let subsequent =
        detect_subsequent_legacy_writes(&stored_baselines[0].baseline, &fresh_legacy_inv);
    assert_eq!(subsequent.len(), 1);

    // (c) Competing incompatible baseline -> skips automatic selection in BOTH
    //     listing orders (normal & reversed)!
    let competing_enc = build_migration_baseline(
        &dest.library_id,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &fresh_legacy_inv.library,
        &fresh_legacy_inv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_ne!(competing_enc.object_key, baseline_key);
    provider
        .inject_remote_object(competing_enc.object_key.clone(), competing_enc.bytes.clone())
        .unwrap();

    for reversed in [false, true] {
        provider.set_list_order_reversed(reversed);
        let p_comp = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
        assert!(!p_comp.can_commit);
        assert!(p_comp.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::MultipleIncompatibleBaselines { candidate_baseline_ids, .. }
            if candidate_baseline_ids.len() == 2
        )));
    }
    provider.set_list_order_reversed(false);
    provider.delete(&competing_enc.object_key).unwrap();

    // (d) Writer pruning NEVER deletes the shared MigrationBaseline object!
    let token_a = com_a.binding_token.unwrap();
    let prune_out = prune_local_writer_history(
        &db_a,
        &token_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        40_200,
    )
    .unwrap();
    assert!(!matches!(prune_out, PruneOutcome::SkippedUnsafe { .. }));
    assert!(provider.head(&baseline_key).unwrap().is_some());
}

// -----------------------------------------------------------------------------
// 9. Stale preview (standalone MCP write!), cross-account cancel, low space,
//    copy failure, cancellation, crash boundaries, restart, verified rollback
// -----------------------------------------------------------------------------

#[test]
fn stale_preview_from_standalone_mcp_write_and_cross_account_cancellation() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-alice", "lib-mcp-stale");

    let (dir, db) = new_db();
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest),
        observed_account_id: Some("acct-alice".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
    assert!(preview.can_commit);

    let mut wrong_acct_req = req.clone();
    wrong_acct_req.observed_account_id = Some("acct-bob".to_string());
    let cancel = CancellationToken::new();
    let err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: wrong_acct_req,
            expected_preview_fingerprint: preview.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(50_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::AccountChanged { .. }));
    assert!(provider.ops().is_empty());

    // Standalone MCP connection mutates SQLite between preview and commit!
    let mcp_db = Db::open_readwrite(&dir.path().join("quill.db")).unwrap();
    mcp_db
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO collections (id, name, sort_order, created_at, updated_at)
                 VALUES ('col-mcp', 'MCP Shelf', 1, 50500, 50500)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    let stale_err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: preview.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(51_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(stale_err, RecoveryError::StalePreview { .. }));
    assert!(provider.ops().is_empty());
    let col_count: i64 = db
        .reader()
        .query_row("SELECT COUNT(*) FROM collections WHERE id = 'col-mcp'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(col_count, 1);
}

#[test]
fn low_space_copy_failure_and_cancellation_leave_library_and_originals_intact() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let orig_fp = legacy_src.original_fingerprint();
    let (_dir, db) = new_db();
    let db_fp_before = db_fingerprint_now(&db);

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();

    let cancel = CancellationToken::new();
    let low_err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: preview.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(60_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &FixedSpaceProvider { available_bytes: 512 },
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(low_err, RecoveryError::InsufficientSpace { .. }));
    assert_eq!(db_fingerprint_now(&db), db_fp_before);

    let mut fail_copy = |book_id: &str| -> Result<(), String> {
        Err(format!("injected disk I/O error copying {book_id}"))
    };
    let copy_err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: preview.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(60_100),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        Some(&mut fail_copy),
    )
    .unwrap_err();
    assert!(matches!(copy_err, RecoveryError::StagingCopyFailed { .. }));
    assert_eq!(db_fingerprint_now(&db), db_fp_before);

    cancel.cancel();
    let cancel_err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: preview.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(60_200),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(cancel_err, RecoveryError::Cancelled { .. }));
    assert_eq!(db_fingerprint_now(&db), db_fp_before);
    assert_eq!(legacy_src.original_fingerprint(), orig_fp);
}

#[test]
fn interrupted_before_and_after_commit_restart_and_verified_rollback() {
    let (legacy_src, dune_bytes, _dune_cover) = build_signature_legacy_source();
    let orig_fp = legacy_src.original_fingerprint();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-crash");

    let (dir, db) = new_db();
    let pre_book_bytes = epub_bytes("pre-existing-local-book");
    fs::write(dir.path().join("books/pre-local.epub"), &pre_book_bytes).unwrap();
    insert_book_row(
        &db,
        "pre-local",
        "Pre-Existing Book",
        "Author",
        "books/pre-local.epub",
        "epub",
        "reading",
        12,
        None,
        500,
        500,
        "migration",
        None,
        None,
    );
    let db_fp_initial = db_fingerprint_now(&db);

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // 1. Interrupt at `AfterFileInstallBeforeDbCommit` (files copied, DB NOT committed!)
    let preview1 = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
    let cancel = CancellationToken::new();
    let mut hook_before_db = |boundary: RecoveryBoundary, _run_id: &str| {
        if boundary == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
            Err("simulated crash before SQLite commit".to_string())
        } else {
            Ok(())
        }
    };
    let err1 = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: preview1.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(70_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut hook_before_db),
        None,
    )
    .unwrap_err();
    let crashed_run_1 = match err1 {
        RecoveryError::InterruptedAtBoundary {
            boundary: RecoveryBoundary::AfterFileInstallBeforeDbCommit,
            run_id,
            ..
        } => run_id,
        other => panic!("unexpected error: {other:?}"),
    };
    assert!(dir.path().join("books/book-dune.epub").exists());
    assert_eq!(db_fingerprint_now(&db), db_fp_initial);
    assert!(provider.ops().is_empty());

    // Simulate process restart by reopening a fresh `Db::init`!
    drop(db);
    let db = Db::init(dir.path()).unwrap();
    let ev_after_crash = detect_local_evidence(&db).unwrap();
    assert!(ev_after_crash.incomplete_recovery_run_ids.contains(&crashed_run_1));

    let res1 = resume_recovery::<SimulatedProvider>(
        &db,
        &crashed_run_1,
        None,
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(70_100),
    )
    .unwrap();
    assert_eq!(res1.final_phase, RecoveryRunPhase::RolledBack);
    assert!(res1.restored_from_rollback);
    assert!(!dir.path().join("books/book-dune.epub").exists());
    assert_eq!(
        fs::read(dir.path().join("books/pre-local.epub")).unwrap(),
        pre_book_bytes
    );
    assert_eq!(db_fingerprint_now(&db), db_fp_initial);

    // 2. Interrupt AFTER SQLite commit (`AfterDbCommitBeforePublish`)!
    let preview2 = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
    let mut hook_after_db = |boundary: RecoveryBoundary, _run_id: &str| {
        if boundary == RecoveryBoundary::AfterDbCommitBeforePublish {
            Err("simulated crash after SQLite commit before publish".to_string())
        } else {
            Ok(())
        }
    };
    let err2 = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: preview2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(71_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut hook_after_db),
        None,
    )
    .unwrap_err();
    let crashed_run_2 = match err2 {
        RecoveryError::InterruptedAtBoundary {
            boundary: RecoveryBoundary::AfterDbCommitBeforePublish,
            run_id,
            ..
        } => run_id,
        other => panic!("unexpected error: {other:?}"),
    };
    assert!(dir.path().join("books/book-dune.epub").exists());
    assert_eq!(fs::read(dir.path().join("books/book-dune.epub")).unwrap(), dune_bytes);
    assert!(provider.ops().is_empty());

    drop(db);
    let db = Db::init(dir.path()).unwrap();
    let res2_stage = resume_recovery(
        &db,
        &crashed_run_2,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(71_100),
    )
    .unwrap();
    assert_eq!(res2_stage.final_phase, RecoveryRunPhase::Publishing);
    provider.confirm_all_staged().unwrap();
    let res2_done = resume_recovery(
        &db,
        &crashed_run_2,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(71_200),
    )
    .unwrap();
    assert_eq!(res2_done.final_phase, RecoveryRunPhase::Completed);
    assert!(res2_done.baseline_confirmed);

    // 3. Explicit verified rollback restores pre-run books/files & capture
    //    state AND rotates writer_id so published counters/generations can
    //    never be reused!
    let published_writer = load_local_state(&db).unwrap().writer_id;
    let rb = rollback_recovery_run(&db, &crashed_run_2).unwrap();
    assert_eq!(rb.run_id, crashed_run_2);
    assert_ne!(
        load_local_state(&db).unwrap().writer_id,
        published_writer,
        "rolling back a published v2 run must rotate writer_id"
    );
    let _ = db_fp_initial;
    let book_ids_after_rb: Vec<String> = {
        let conn = db.reader();
        let mut stmt = conn.prepare("SELECT id FROM books ORDER BY id ASC").unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(book_ids_after_rb, vec!["pre-local".to_string()]);
    assert!(!dir.path().join("books/book-dune.epub").exists());
    assert_eq!(
        fs::read(dir.path().join("books/pre-local.epub")).unwrap(),
        pre_book_bytes
    );
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
    assert!(load_active_destination(&db).unwrap().is_none());
    assert_eq!(legacy_src.original_fingerprint(), orig_fp);

    // 4. Tampered rollback file fails verification BEFORE mutating live DB!
    let manifest_path = dir
        .path()
        .join(RECOVERY_RUNS_REL_DIR)
        .join(&crashed_run_2)
        .join("rollback/manifest.json");
    fs::write(&manifest_path, b"{\"tampered\":true}").unwrap();
    let rb_err = rollback_recovery_run(&db, &crashed_run_2).unwrap_err();
    assert!(matches!(
        rb_err,
        RecoveryError::RollbackVerificationFailed { .. }
    ));

    // 5. Explicit cancel_recovery_run on AfterRollbackVerified leaves DB untouched.
    let db_fp_before_cancel = db_fingerprint_now(&db);
    let mut hook_rb = |boundary: RecoveryBoundary, _run_id: &str| {
        if boundary == RecoveryBoundary::AfterRollbackVerified {
            Err("pause at rollback verified".to_string())
        } else {
            Ok(())
        }
    };
    let local_req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let p_cancel =
        preview_recovery::<SimulatedProvider>(&db, &local_req, Some(&legacy_src), None).unwrap();
    let run_cancel_id = match commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: local_req,
            expected_preview_fingerprint: p_cancel.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(72_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut hook_rb),
        None,
    )
    .unwrap_err()
    {
        RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(
        cancel_recovery_run(&db, &run_cancel_id).unwrap(),
        RecoveryRunPhase::Cancelled
    );
    assert_eq!(db_fingerprint_now(&db), db_fp_before_cancel);
}

// -----------------------------------------------------------------------------
// 10. Ambiguous difference surfaced for decision & M2 conflict preservation
// -----------------------------------------------------------------------------

#[test]
fn ambiguous_difference_requires_decision_and_keep_both_preserves_m2_conflict() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-ambig");

    let (_dir_a, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let cancel = CancellationToken::new();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(80_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let _ = resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(80_100),
    )
    .unwrap();

    let (dir_c, db_c) = new_db();
    fs::write(dir_c.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db_c,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        65,
        Some("epubcfi(/6/12!/4)"),
        1_000,
        4_000,
        "dev-unknown-uncovered",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db_c, "book-dune", Some("Arrakis"), Some("Sci-Fi"));

    let req_c = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_c = preview_recovery(&db_c, &req_c, None, Some(&provider)).unwrap();
    assert!(prev_c.can_commit);
    assert_eq!(prev_c.counts.conflicts_requiring_decision, 1);
    assert_eq!(prev_c.conflicts[0].kind, ConflictKind::AmbiguousFieldDifference);
    let cid = prev_c.conflicts[0].conflict_id.clone();

    let missing = commit_recovery(
        &db_c,
        &RecoveryConfirmation {
            request: req_c.clone(),
            expected_preview_fingerprint: prev_c.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(81_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(missing, RecoveryError::MissingDecision { .. }));

    let mut decisions = BTreeMap::new();
    decisions.insert(cid, ConflictDecisionChoice::KeepBothAsConflict);
    let com_c = commit_recovery(
        &db_c,
        &RecoveryConfirmation {
            request: req_c,
            expected_preview_fingerprint: prev_c.preview_fingerprint,
            decisions,
            publish_approved: true,
            now_ms: Some(81_100),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let _ = resume_recovery(
        &db_c,
        &com_c.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(81_200),
    )
    .unwrap();

    let rs_proj = load_replica_state(&db_c)
        .unwrap()
        .project()
        .reading_states
        .get("book-dune")
        .unwrap()
        .clone();
    assert!(rs_proj.has_conflict);
    assert_eq!(rs_proj.projected.unwrap().progress, 80);
    assert_eq!(rs_proj.alternates.len(), 1);
    assert_eq!(rs_proj.alternates[0].position.progress, 65);
}

// -----------------------------------------------------------------------------
// 11. Strict baseline wire decoder rejections & replay cursor non-trust
// -----------------------------------------------------------------------------

#[test]
fn migration_baseline_decoder_fails_closed_on_tampered_and_unsupported_inputs() {
    let lib = LibraryId::parse("lib-strict").unwrap();
    let other_lib = LibraryId::parse("lib-other").unwrap();

    let bad_v = br#"{"format_version":99,"protection_mode":"unencrypted_test_draft"}"#;
    let key_v = ObjectKey::migration_baseline(lib.clone(), Sha256Digest::from_bytes(bad_v));
    let err =
        decode_migration_baseline(&lib, PublicationRuntimeMode::OfflineSimulator, &key_v, bad_v)
            .unwrap_err();
    assert!(matches!(
        err,
        RecoveryError::Format(crate::sync::format::FormatError::UnsupportedFormatVersion {
            version: 99
        })
    ));

    let bad_mode = br#"{"format_version":2,"protection_mode":"future_e2ee_v1"}"#;
    let key_m = ObjectKey::migration_baseline(lib.clone(), Sha256Digest::from_bytes(bad_mode));
    let err = decode_migration_baseline(
        &lib,
        PublicationRuntimeMode::OfflineSimulator,
        &key_m,
        bad_mode,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        RecoveryError::Format(crate::sync::format::FormatError::UnsupportedProtectionMode { .. })
    ));

    let err = decode_migration_baseline(
        &other_lib,
        PublicationRuntimeMode::OfflineSimulator,
        &key_m,
        bad_mode,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        RecoveryError::Format(crate::sync::format::FormatError::CrossLibraryObject { .. })
    ));

    let wrong_key =
        ObjectKey::migration_baseline(lib.clone(), Sha256Digest::from_bytes(b"different"));
    let err = decode_migration_baseline(
        &lib,
        PublicationRuntimeMode::OfflineSimulator,
        &wrong_key,
        bad_v,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        RecoveryError::Format(crate::sync::format::FormatError::DigestMismatch { .. })
    ));

    let (_dir, db) = new_db();
    db.with_tx(|tx| {
        tx.execute(
            "INSERT INTO _replay_state (peer_device, last_event_id, last_snapshot_id, updated_at)
             VALUES ('dev-mac-a', '01HYZX9999999999999999ZZZZ', '01HYZX9999999999999999ZZZZ', 99999)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let inv = inventory_local_library(&db).unwrap();
    assert!(inv.stored_baseline_ids.is_empty());
    assert!(inv.has_legacy_evidence());
}

#[test]
fn wal_backed_legacy_db_and_evicted_wal_inventory_without_mutating_originals() {
    let legacy_dir = TempDir::new().unwrap();
    fs::create_dir_all(legacy_dir.path().join("books")).unwrap();
    let book_bytes = epub_bytes("wal-legacy-epub");
    fs::write(legacy_dir.path().join("books/book-wal.epub"), &book_bytes).unwrap();

    // Create a real WAL-mode legacy SQLite DB with an UNCHECKPOINTED write
    // residing strictly in `quill.db-wal` (keep a reader connection open while
    // writing so auto-checkpoint does not flush frames back into `quill.db`,
    // then copy raw `quill.db` + `quill.db-wal` into the legacy source dir).
    let work_dir = TempDir::new().unwrap();
    let work_db_path = work_dir.path().join("quill.db");
    {
        let writer = Connection::open(&work_db_path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        Db::run_migrations_on(&writer).unwrap();
        writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();

        // Hold a snapshot reader so the next insert stays strictly inside `quill.db-wal`.
        let reader = Connection::open(&work_db_path).unwrap();
        reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM books;").unwrap();

        writer
            .execute(
                "INSERT INTO books
                 (id, title, author, description, cover_path, file_path, format, genre, pages,
                  status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
                 VALUES ('book-wal', 'WAL Only Title', 'Author W', NULL, NULL, 'books/book-wal.epub',
                         'epub', NULL, NULL, 'reading', 55, 'epubcfi(/6/10!)', 1000, 3000, 'dev-legacy-wal', NULL)",
                [],
            )
            .unwrap();

        // Copy raw `quill.db` + `quill.db-wal` while WAL is uncheckpointed!
        let db_raw = fs::read(&work_db_path).unwrap();
        let wal_raw = fs::read(work_dir.path().join("quill.db-wal")).unwrap();
        assert!(!wal_raw.is_empty(), "expected non-empty uncheckpointed WAL");
        fs::write(legacy_dir.path().join("quill.db"), &db_raw).unwrap();
        fs::write(legacy_dir.path().join("quill.db-wal"), &wal_raw).unwrap();
        reader.execute_batch("COMMIT;").unwrap();
    }

    let dir_src = DirectoryLegacySource::new(legacy_dir.path().to_path_buf(), "wal-legacy-dir");
    let orig_digest = dir_src.original_tree_digest().unwrap();

    let (_local_dir, local_db) = new_db();
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let preview = preview_recovery::<SimulatedProvider>(&local_db, &req, Some(&dir_src), None).unwrap();
    assert!(preview.can_commit, "blockers: {:?}", preview.blockers);
    assert_eq!(preview.books_to_add_locally, vec!["book-wal"]);
    assert_eq!(
        preview.projected_preview.books["book-wal"].title.as_deref(),
        Some("WAL Only Title")
    );
    assert_eq!(
        preview.projected_preview.reading_states["book-wal"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        55
    );
    // Original `quill.db` and `quill.db-wal` are 100% untouched!
    assert_eq!(dir_src.original_tree_digest().unwrap(), orig_digest);

    // If `quill.db-wal` is evicted (`.quill.db-wal.icloud`), preview MUST block
    // rather than silently reading stale uncheckpointed `quill.db`.
    fs::remove_file(legacy_dir.path().join("quill.db-wal")).unwrap();
    fs::write(legacy_dir.path().join(".quill.db-wal.icloud"), b"evicted-wal").unwrap();
    let preview_evicted =
        preview_recovery::<SimulatedProvider>(&local_db, &req, Some(&dir_src), None).unwrap();
    assert!(!preview_evicted.can_commit);
    assert!(preview_evicted.unresolved.iter().any(|u| matches!(
        u,
        UnresolvedItem::EvictedLegacyMetadata { kind, .. } if kind == "legacy_db_wal"
    )));
}

#[test]
fn uncovered_pre_sync_migration_row_never_silently_overwritten_and_orphan_annotation_flagged() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-pre-sync-guard");

    let (_dir_a, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let cancel = CancellationToken::new();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(90_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let _ = resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(90_100),
    )
    .unwrap();

    // Uncovered local device with `updated_by_device = "migration"` and older
    // `updated_at = 2_000 < 5_000`, PLUS an orphan highlight for a missing book.
    let (dir_u, db_u) = new_db();
    write_device_json(dir_u.path(), "dev-never-synced");
    fs::write(dir_u.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db_u,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        35,
        Some("epubcfi(/6/6!)"),
        1_000,
        2_000,
        "migration",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db_u, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_highlight_row(
        &db_u,
        "hl-orphan",
        "book-missing-parent",
        "epubcfi(/6/2!)",
        "yellow",
        Some("Orphan note"),
        None,
        1_500,
        1_500,
        "migration",
    );

    let req_u = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_u = preview_recovery(&db_u, &req_u, None, Some(&provider)).unwrap();
    assert!(prev_u.conflicts.iter().any(|c| {
        c.conflict_id == "book:book-dune:reading_state"
            && c.kind == ConflictKind::AmbiguousFieldDifference
            && c.requires_decision
    }));
    assert!(!prev_u.can_commit);
    assert!(prev_u
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::UnresolvedOwnership { .. })));
    assert!(prev_u.unresolved.iter().any(|u| matches!(
        u,
        UnresolvedItem::OrphanAnnotation {
            entity_kind,
            entity_id,
            missing_parent_id,
            ..
        } if entity_kind == "highlight"
            && entity_id == "hl-orphan"
            && missing_parent_id == "book-missing-parent"
    )));
}

// -----------------------------------------------------------------------------
// 11. Round-2 review regression suite (Findings 1–10)
// -----------------------------------------------------------------------------

#[test]
fn finding_1_crash_after_db_commit_before_journal_and_interrupted_rollback_restart() {
    let (legacy_src, dune_bytes, _) = build_signature_legacy_source();
    let (dir, db) = new_db();
    let cancel = CancellationToken::new();

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    assert!(prev.can_commit);

    // Crash right AFTER `tx.commit()` and BEFORE `journal.json` advances from `ApplyingFiles`!
    let mut crashed_run_id = String::new();
    let mut hook = |boundary: RecoveryBoundary, run_id: &str| {
        if boundary == RecoveryBoundary::AfterDbCommitBeforeJournalUpdate {
            crashed_run_id = run_id.to_string();
            return Err("simulated power loss between SQLite commit and journal update".into());
        }
        Ok(())
    };
    let err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(110_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut hook),
        None,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        RecoveryError::InterruptedAtBoundary {
            boundary: RecoveryBoundary::AfterDbCommitBeforeJournalUpdate,
            ..
        }
    ));

    // Journal on disk still says `ApplyingFiles`, yet SQLite committed!
    let journal_path = dir
        .path()
        .join(RECOVERY_RUNS_REL_DIR)
        .join(&crashed_run_id)
        .join("journal.json");
    let raw_journal = fs::read_to_string(&journal_path).unwrap();
    assert!(raw_journal.contains("\"applying_files\""));

    // Calling `cancel_recovery_run` MUST see authoritative SQLite `DbCommitted`
    // and MUST NOT delete the committed book file or rows!
    let cancel_phase = cancel_recovery_run(&db, &crashed_run_id).unwrap();
    assert_eq!(cancel_phase, RecoveryRunPhase::DbCommitted);
    assert_eq!(fs::read(dir.path().join("books/book-dune.epub")).unwrap(), dune_bytes);

    // Now calling `resume_recovery` advances cleanly to `Completed` while preserving book & DB!
    let resumed = resume_recovery::<SimulatedProvider>(
        &db,
        &crashed_run_id,
        None,
        PublicationRuntimeMode::OfflineSimulator,
        None,
        Some(110_100),
    )
    .unwrap();
    assert_eq!(resumed.previous_phase, RecoveryRunPhase::DbCommitted);
    assert_eq!(resumed.final_phase, RecoveryRunPhase::Completed);
    assert!(!resumed.restored_from_rollback);
    assert_eq!(fs::read(dir.path().join("books/book-dune.epub")).unwrap(), dune_bytes);

    // Explicit rollback interrupted right AFTER SQLite restore and BEFORE file
    // restoration leaves `RollingBack` and completes cleanly via `resume_recovery`!
    let mut rb_hook = |boundary: RollbackBoundary, _rid: &str| {
        if boundary == RollbackBoundary::AfterDbRestoreBeforeFileRestore {
            return Err("simulated crash mid-rollback after DB restore".into());
        }
        Ok(())
    };
    let rb_err = rollback_recovery_run_with_hook(&db, &crashed_run_id, Some(&mut rb_hook))
        .unwrap_err();
    assert!(matches!(
        rb_err,
        RecoveryError::RollbackInterruptedAtBoundary {
            boundary: RollbackBoundary::AfterDbRestoreBeforeFileRestore,
            ..
        }
    ));
    // Book file is still on disk until resume completes file restoration, while DB is already restored!
    assert!(dir.path().join("books/book-dune.epub").exists());
    let book_cnt: i64 = db
        .reader()
        .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
        .unwrap();
    assert_eq!(book_cnt, 0);

    // Resume completes `RollingBack` -> `RolledBack` and removes our run-owned file!
    let resumed_rb = resume_recovery::<SimulatedProvider>(
        &db,
        &crashed_run_id,
        None,
        PublicationRuntimeMode::OfflineSimulator,
        None,
        Some(110_200),
    )
    .unwrap();
    assert_eq!(resumed_rb.previous_phase, RecoveryRunPhase::RollingBack);
    assert_eq!(resumed_rb.final_phase, RecoveryRunPhase::RolledBack);
    assert!(resumed_rb.restored_from_rollback);
    assert!(!dir.path().join("books/book-dune.epub").exists());
}

#[test]
fn finding_2_concurrent_mcp_book_survives_stale_commit_and_stale_rollback_rejected() {
    let (legacy_src, _dune_bytes, _) = build_signature_legacy_source();
    let (dir, db) = new_db();
    let cancel = CancellationToken::new();

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();

    // Simulate a standalone MCP process importing a brand-new book (both DB row
    // AND `books/mcp-concurrent.epub` on disk) right AFTER `ApplyingFiles` and
    // BEFORE `BEGIN IMMEDIATE`!
    let mcp_epub = epub_bytes("mcp-concurrent-book");
    let mcp_path = dir.path().join("books/mcp-concurrent.epub");
    let db_path = dir.path().join("quill.db");
    let mut hook = |boundary: RecoveryBoundary, _run_id: &str| {
        if boundary == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
            fs::write(&mcp_path, &mcp_epub).unwrap();
            let ext_conn = Connection::open(&db_path).unwrap();
            ext_conn
                .execute(
                    "INSERT INTO books
                     (id, title, author, description, cover_path, file_path, format, genre, pages,
                      status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
                     VALUES ('book-mcp', 'MCP Book', 'MCP Author', NULL, NULL, 'books/mcp-concurrent.epub',
                             'epub', NULL, NULL, 'unread', 0, NULL, 120000, 120000, 'migration', NULL)",
                    [],
                )
                .unwrap();
        }
        Ok(())
    };

    let err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(120_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut hook),
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::StalePreview { .. }));

    // Run-owned `books/book-dune.epub` was cleanly undone, while BOTH the
    // concurrent MCP book's DB row AND its bytes on disk survive 100% intact!
    assert!(!dir.path().join("books/book-dune.epub").exists());
    assert_eq!(fs::read(&mcp_path).unwrap(), mcp_epub);
    let mcp_title: String = db
        .reader()
        .query_row("SELECT title FROM books WHERE id = 'book-mcp'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(mcp_title, "MCP Book");

    // Now commit cleanly on a fresh preview, then perform a subsequent user DB
    // edit -> explicit rollback MUST be rejected with `RollbackRejectedStale`!
    let prev2 = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    let com2 = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: prev2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(120_500),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(com2.phase, RecoveryRunPhase::Completed);

    // Subsequent edit after commit
    insert_highlight_row(
        &db,
        "hl-after-recovery",
        "book-dune",
        "epubcfi(/6/8!/2)",
        "green",
        Some("Created after recovery"),
        None,
        121_000,
        121_000,
        "migration",
    );
    let stale_rb_err = rollback_recovery_run(&db, &com2.run_id).unwrap_err();
    assert!(matches!(
        stale_rb_err,
        RecoveryError::RollbackRejectedStale { .. }
    ));
    // Later highlight and recovered book remain completely intact!
    let hl_exists: i64 = db
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM highlights WHERE id = 'hl-after-recovery'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hl_exists, 1);

    // (R5 Finding 4) Concurrent second-connection row adopting the ALREADY-INSTALLED
    // `books/book-dune.epub` during `AfterFileInstallBeforeDbCommit` MUST NOT
    // have its bytes unlinked by pre-commit undo, AND resuming/cancelling an
    // earlier `ApplyingFiles` run after a later run adopted `books/book-dune.epub`
    // MUST likewise preserve `books/book-dune.epub`!
    {
        let (dir_adopt, db_adopt) = new_db();
        let req_adopt = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a =
            preview_recovery::<SimulatedProvider>(&db_adopt, &req_adopt, Some(&legacy_src), None)
                .unwrap();
        let db_path_a = dir_adopt.path().join("quill.db");
        let mut adopt_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
                let ext_conn = Connection::open(&db_path_a).unwrap();
                ext_conn
                    .execute(
                        "INSERT INTO books
                         (id, title, author, description, cover_path, file_path, format, genre, pages,
                          status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
                         VALUES ('book-adopted', 'Adopted Dune', 'Auth', NULL, NULL, 'books/book-dune.epub',
                                 'epub', NULL, NULL, 'unread', 0, NULL, 122000, 122000, 'migration', NULL)",
                        [],
                    )
                    .unwrap();
            }
            Ok(())
        };
        let err_a = commit_recovery::<SimulatedProvider>(
            &db_adopt,
            &RecoveryConfirmation {
                request: req_adopt.clone(),
                expected_preview_fingerprint: prev_a.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(122_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut adopt_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err_a, RecoveryError::StalePreview { .. }));
        assert!(
            dir_adopt.path().join("books/book-dune.epub").exists(),
            "pre-commit undo MUST NOT unlink books/book-dune.epub adopted by concurrent row!"
        );
        let adopted_cnt: i64 = db_adopt
            .reader()
            .query_row("SELECT COUNT(*) FROM books WHERE id = 'book-adopted'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(adopted_cnt, 1);

        // Also test an earlier paused `ApplyingFiles` run resumed AFTER a later
        // row adopted `books/book-dune.epub`: resume undo MUST preserve bytes!
        let (dir_r2, db_r2) = new_db();
        let prev_r2 =
            preview_recovery::<SimulatedProvider>(&db_r2, &req_adopt, Some(&legacy_src), None)
                .unwrap();
        let mut pause_apply = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
                Err("pause before commit".to_string())
            } else {
                Ok(())
            }
        };
        let paused_run_id = match commit_recovery::<SimulatedProvider>(
            &db_r2,
            &RecoveryConfirmation {
                request: req_adopt,
                expected_preview_fingerprint: prev_r2.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(123_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut pause_apply),
            None,
        )
        .unwrap_err()
        {
            RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(dir_r2.path().join("books/book-dune.epub").exists());
        // Later row adopts `books/book-dune.epub`!
        insert_book_row(
            &db_r2,
            "book-later-adopted",
            "Later Adopted",
            "Auth",
            "books/book-dune.epub",
            "epub",
            "reading",
            5,
            None,
            123_050,
            123_050,
            "migration",
            None,
            None,
        );
        resume_recovery::<SimulatedProvider>(
            &db_r2,
            &paused_run_id,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(123_100),
        )
        .unwrap();
        assert!(
            dir_r2.path().join("books/book-dune.epub").exists(),
            "resuming earlier ApplyingFiles run MUST NOT unlink file adopted by later row!"
        );
    }
}

#[test]
fn finding_3_file_collisions_symlinks_unsafe_paths_and_source_aliasing_refused() {
    let (legacy_src, dune_bytes, _) = build_signature_legacy_source();
    let (dir, db) = new_db();
    let cancel = CancellationToken::new();

    // 1. Existing local book occupies `books/book-dune.epub` with a DIFFERENT
    //    book ID and different bytes! Recovery MUST allocate a distinct safe
    //    path (`books/book-dune-2.epub`) without clobbering the existing book!
    let existing_bytes = epub_bytes("pre-existing-occupant-book");
    fs::write(dir.path().join("books/book-dune.epub"), &existing_bytes).unwrap();
    insert_book_row(
        &db,
        "book-local-occupant",
        "Local Occupant",
        "Local Author",
        "books/book-dune.epub",
        "epub",
        "reading",
        10,
        None,
        500,
        500,
        "migration",
        None,
        None,
    );

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    assert!(prev.can_commit);
    let com = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(130_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(com.phase, RecoveryRunPhase::Completed);

    // Pre-existing occupant bytes are UNTOUCHED, while `book-dune` got a
    // distinct safe path containing exact `dune_bytes`!
    assert_eq!(
        fs::read(dir.path().join("books/book-dune.epub")).unwrap(),
        existing_bytes
    );
    let dune_rel_path: String = db
        .reader()
        .query_row(
            "SELECT file_path FROM books WHERE id = 'book-dune'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(dune_rel_path, "books/book-dune.epub");
    assert_eq!(fs::read(dir.path().join(&dune_rel_path)).unwrap(), dune_bytes);

    // 2. Source directory aliasing the active library directory MUST be refused!
    let alias_src = DirectoryLegacySource::new(dir.path().to_path_buf(), "alias-active-dir");
    let alias_prev =
        preview_recovery::<SimulatedProvider>(&db, &req, Some(&alias_src), None).unwrap();
    assert!(!alias_prev.can_commit);
    assert!(alias_prev
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::SourceAliasesActiveLibrary)));

    // 3. Symlinked parent directory (`logs/` symlink) in DirectoryLegacySource MUST fail closed!
    #[cfg(unix)]
    {
        let real_logs = TempDir::new().unwrap();
        let sym_root = TempDir::new().unwrap();
        std::os::unix::fs::symlink(real_logs.path(), sym_root.path().join("logs")).unwrap();
        let sym_src = DirectoryLegacySource::new(sym_root.path().to_path_buf(), "symlink-logs");
        let sym_prev =
            preview_recovery::<SimulatedProvider>(&db, &req, Some(&sym_src), None).unwrap();
        assert!(!sym_prev.can_commit);
        assert!(sym_prev
            .unresolved
            .iter()
            .any(|u| matches!(u, UnresolvedItem::IncompleteSourceListing { .. })));
    }

    // 4. Unsafe legacy `../evil.epub` path MUST NOT strip to basename; it MUST fail closed!
    let mut unsafe_src = SimulatedLegacySource::new("unsafe-path-src");
    let mut st = LegacySnapshotState::default();
    st.books.insert(
        "book-unsafe".to_string(),
        LegacyBookRow {
            title: "Unsafe".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "../evil.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 1_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    unsafe_src
        .insert_bytes(
            "logs/dev-a.snapshot.json",
            serde_json::to_vec(&LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX000000000000000UNSAF".to_string(),
                device: "dev-a".to_string(),
                generated_at: 1_000,
                truncated_before: None,
                state: st,
            })
            .unwrap(),
        )
        .unwrap();
    unsafe_src
        .insert_bytes("books/evil.epub", epub_bytes("evil-basename"))
        .unwrap();
    let unsafe_prev =
        preview_recovery::<SimulatedProvider>(&db, &req, Some(&unsafe_src), None).unwrap();
    assert!(!unsafe_prev.can_commit);
    assert!(unsafe_prev
        .diagnostics
        .iter()
        .any(|d| matches!(d, RecoveryDiagnostic::InvalidAssetPayload { book_id, .. } if book_id == "book-unsafe")));
}

#[test]
fn finding_4_orphan_blocks_commit_and_child_anchor_mismatch_refused() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let (dir, db) = new_db();
    let cancel = CancellationToken::new();

    // Local highlight `hl-shared` carries the SAME ID as legacy `hl-shared`
    // (`book-dune`, `epubcfi(/6/4!/2,/1:0,/1:12)`), but with a DIFFERENT
    // immutable `cfi_range` anchor!
    fs::write(dir.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        80,
        Some("epubcfi(/6/16!/4/2)"),
        1_000,
        5_000,
        "dev-mac-a",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_highlight_row(
        &db,
        "hl-shared",
        "book-dune",
        "epubcfi(/6/99!/2,/1:0,/1:5)", // mismatched immutable cfi_range!
        "yellow",
        Some("Fear is the mind-killer"),
        Some("I must not fear"),
        2_500,
        2_500,
        "dev-mac-a",
    );

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    assert!(!prev.can_commit);
    assert!(prev.conflicts.iter().any(|c| {
        c.entity_id == "hl-shared" && c.kind == ConflictKind::AnchorMismatch
    }));
    assert!(prev
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::AnchorConflicts { .. })));

    // Attempting commit MUST fail closed with `RecoveryError::Blocked` and leave DB untouched!
    let fp_before = db_fingerprint_now(&db);
    let err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(140_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::Blocked { .. }));
    assert_eq!(db_fingerprint_now(&db), fp_before);
}

#[test]
fn finding_5_per_field_provenance_cross_device_post_m1_and_baseline_validation() {
    // 1. Device B logged an event at ts=2000 (progress=20), while locally holding
    //    an UNLOGGED edit progress=65 at ts=1800 (< 2000!). Coarse max-ts coverage
    //    would have wrongly discarded 65%; exact `observed_legacy_states` MUST
    //    surface `AmbiguousFieldDifference` requiring a decision!
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let (dir_b, db_b) = new_db();
    write_device_json(dir_b.path(), "dev-mac-b");
    fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db_b,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        65,
        Some("epubcfi(/6/12!)"),
        1_000,
        1_800,
        "dev-mac-b",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));

    let req_local = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_b =
        preview_recovery::<SimulatedProvider>(&db_b, &req_local, Some(&legacy_src), None).unwrap();
    assert!(
        prev_b.conflicts.iter().any(|c| {
            c.conflict_id == "book:book-dune:reading_state"
                && c.kind == ConflictKind::AmbiguousFieldDifference
                && c.requires_decision
        }),
        "unlogged 65% at ts=1800 must NOT be discarded by unrelated log event at ts=2000"
    );

    // 2. `decode_migration_baseline` rejects tampered `baseline_writer_id` and
    //    contradictory alive-and-tombstoned entity!
    let inv = inventory_legacy_source(&legacy_src).unwrap();
    let lib_id = LibraryId::parse("lib-f5-verify").unwrap();
    let enc = build_migration_baseline(
        &lib_id,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &inv.library,
        &inv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();

    let mut tampered_writer: serde_json::Value = serde_json::from_slice(&enc.bytes).unwrap();
    tampered_writer["baseline_writer_id"] =
        serde_json::json!("99999999-9999-4999-8999-999999999999");
    let bad_writer_bytes = serde_json::to_vec(&tampered_writer).unwrap();
    let bad_writer_key =
        ObjectKey::migration_baseline(lib_id.clone(), Sha256Digest::from_bytes(&bad_writer_bytes));
    assert!(decode_migration_baseline(
        &lib_id,
        PublicationRuntimeMode::OfflineSimulator,
        &bad_writer_key,
        &bad_writer_bytes,
    )
    .is_err());

    let mut contradictory: serde_json::Value = serde_json::from_slice(&enc.bytes).unwrap();
    contradictory["tombstones"]["book"]["book-dune"] = serde_json::json!(9999);
    let bad_tomb_bytes = serde_json::to_vec(&contradictory).unwrap();
    let bad_tomb_key =
        ObjectKey::migration_baseline(lib_id.clone(), Sha256Digest::from_bytes(&bad_tomb_bytes));
    assert!(decode_migration_baseline(
        &lib_id,
        PublicationRuntimeMode::OfflineSimulator,
        &bad_tomb_key,
        &bad_tomb_bytes,
    )
    .is_err());

    // 3. Unreferenced remote baseline when active remote writers exist MUST NOT
    //    be silently reused (must block with `MissingOrDelayedBaseline`)!
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-f5-unreferenced");
    let (_da, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let real_bl_key = prev_a.encoded_baseline.as_ref().unwrap().object_key.clone();
    let cancel = CancellationToken::new();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(150_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(150_100),
    )
    .unwrap();

    // Hide the REAL referenced baseline and upload a DIFFERENT valid unreferenced baseline!
    provider.hide_key(real_bl_key);
    let mut other_src = SimulatedLegacySource::new("other-unreferenced-src");
    let other_epub = epub_bytes("other-book");
    other_src
        .insert_bytes("books/book-other.epub", other_epub)
        .unwrap();
    let mut ost = LegacySnapshotState::default();
    ost.books.insert(
        "book-other".to_string(),
        LegacyBookRow {
            title: "Other".to_string(),
            author: "Author".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/book-other.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 1_000,
            updated_by_device: "dev-other".to_string(),
            cover_data: None,
        },
    );
    other_src
        .insert_bytes(
            "logs/dev-other.snapshot.json",
            serde_json::to_vec(&LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX000000000000000OTHER".to_string(),
                device: "dev-other".to_string(),
                generated_at: 1_000,
                truncated_before: None,
                state: ost,
            })
            .unwrap(),
        )
        .unwrap();
    let other_inv = inventory_legacy_source(&other_src).unwrap();
    let other_bl = build_migration_baseline(
        &dest.library_id,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &other_inv.library,
        &other_inv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    provider
        .put_immutable(&other_bl.object_key, &other_bl.bytes)
        .unwrap();
    provider.confirm_all_staged().unwrap();

    let (_dj, db_j) = new_db();
    let req_j = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_j = preview_recovery(&db_j, &req_j, None, Some(&provider)).unwrap();
    assert!(!prev_j.can_commit);
    assert!(prev_j
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::IncompatibleRemoteBaseline { .. })));
}

#[test]
fn finding_6_local_tombstone_cascade_child_deletes_vocab_reviews_and_repeat_join() {
    // Build a rich legacy source with 2 books, highlights, vocab word, collection,
    // membership, and chat!
    let mut legacy_src = SimulatedLegacySource::new("f6-rich-legacy");
    let dune = epub_bytes("f6-dune");
    let second = epub_bytes("f6-second");
    let cov = png_bytes("f6-cov");
    legacy_src.insert_bytes("books/book-dune.epub", dune.clone()).unwrap();
    legacy_src.insert_bytes("books/book-two.epub", second.clone()).unwrap();
    legacy_src.insert_bytes("covers/book-dune.img", cov.clone()).unwrap();

    let mut st = LegacySnapshotState::default();
    st.books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: Some("Arrakis".to_string()),
            cover_path: Some("covers/book-dune.img".to_string()),
            file_path: "books/book-dune.epub".to_string(),
            genre: Some("Sci-Fi".to_string()),
            pages: Some(412),
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 50,
            current_cfi: Some("epubcfi(/6/10!)".to_string()),
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    st.books.insert(
        "book-two".to_string(),
        LegacyBookRow {
            title: "Book Two".to_string(),
            author: "Author Two".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/book-two.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 1_100,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    st.highlights.insert(
        "hl-del".to_string(),
        LegacyHighlightRow {
            book_id: "book-dune".to_string(),
            cfi_range: "epubcfi(/6/4!/2)".to_string(),
            color: "yellow".to_string(),
            note: Some("To be deleted".to_string()),
            text_content: Some("Quote".to_string()),
            created_at: 1_500,
            updated_at: 1_500,
            updated_by_device: "dev-a".to_string(),
        },
    );
    st.highlights.insert(
        "hl-on-two".to_string(),
        LegacyHighlightRow {
            book_id: "book-two".to_string(),
            cfi_range: "epubcfi(/6/2!/2)".to_string(),
            color: "blue".to_string(),
            note: None,
            text_content: None,
            created_at: 1_500,
            updated_at: 1_500,
            updated_by_device: "dev-a".to_string(),
        },
    );
    st.vocab_words.insert(
        "v-spice".to_string(),
        LegacyVocabRow {
            book_id: "book-dune".to_string(),
            word: "melange".to_string(),
            definition: "the spice".to_string(),
            context_sentence: None,
            context_explanation: None,
            cfi: None,
            mastery: "learning".to_string(),
            review_count: 2,
            next_review_at: Some(5_000),
            created_at: 1_500,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    st.collections.insert(
        "col-1".to_string(),
        LegacyCollectionRow {
            name: "Sci-Fi".to_string(),
            sort_order: 1,
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    st.collection_books.insert(
        "col-1:book-dune".to_string(),
        LegacyCollectionBookRow {
            collection_id: "col-1".to_string(),
            book_id: "book-dune".to_string(),
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    st.chats.insert(
        "chat-1".to_string(),
        LegacyChatRow {
            book_id: "book-dune".to_string(),
            title: "Original Chat".to_string(),
            model: None,
            pinned: false,
            metadata: None,
            created_at: 1_500,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    legacy_src
        .insert_bytes(
            "logs/dev-a.snapshot.json",
            serde_json::to_vec(&LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX000000000000000000F6".to_string(),
                device: "dev-a".to_string(),
                generated_at: 2_500,
                truncated_before: None,
                state: st,
            })
            .unwrap(),
        )
        .unwrap();

    // Device A migrates legacy -> v2.
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-f6-deletes-and-vocab");
    let (_da, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let cancel = CancellationToken::new();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(160_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(160_100),
    )
    .unwrap();

    // Device B (same device `dev-a` offline after M1) has:
    // - Newer local `_tombstones` deleting `book-two` WITHOUT outbox (must cascade `hl-on-two`!)
    // - Pending `highlight.delete` for `hl-del` (already absent from local `highlights`)
    // - Pending `collection.book.remove` for `(col-1, book-dune)` + `collection.rename`
    // - Pending `chat.rename` for `chat-1`
    // - Local `vocab_words` `v-spice` incremented to `review_count = 5` (+3 delta!)
    let (dir_b, db_b) = new_db();
    write_device_json(dir_b.path(), "dev-a");
    fs::write(dir_b.path().join("books/book-dune.epub"), &dune).unwrap();
    insert_book_row(
        &db_b,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        50,
        Some("epubcfi(/6/10!)"),
        1_000,
        2_000,
        "dev-a",
        Some("covers/book-dune.img"),
        Some(&cov),
    );
    set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    db_b.with_tx(|tx| {
        tx.execute(
            "INSERT INTO _tombstones (entity, id, ts) VALUES ('book', 'book-two', 9000)",
            [],
        )?;
        tx.execute(
            "INSERT INTO vocab_words
             (id, book_id, word, definition, context_sentence, context_explanation, cfi,
              mastery, review_count, next_review_at, created_at, updated_at, updated_by_device)
             VALUES ('v-spice', 'book-dune', 'melange', 'the spice', NULL, NULL, NULL,
                     'mastered', 5, 9000, 1500, 9000, 'dev-a')",
            [],
        )?;
        tx.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
             VALUES ('col-1', 'Renamed Sci-Fi', 1, 1000, 9000, 'dev-a')",
            [],
        )?;
        tx.execute(
            "INSERT INTO chats (id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device)
             VALUES ('chat-1', 'book-dune', 'Renamed Chat', NULL, 0, NULL, 1500, 9000, 'dev-a')",
            [],
        )?;
        for (oid, ts, body) in [
            (
                "ob-hl-del",
                9_001i64,
                LegacyEventBody::HighlightDelete {
                    id: "hl-del".to_string(),
                },
            ),
            (
                "ob-col-rm",
                9_002,
                LegacyEventBody::CollectionBookRemove {
                    collection: "col-1".to_string(),
                    book: "book-dune".to_string(),
                },
            ),
            (
                "ob-col-ren",
                9_003,
                LegacyEventBody::CollectionRename {
                    id: "col-1".to_string(),
                    name: "Renamed Sci-Fi".to_string(),
                },
            ),
            (
                "ob-chat-ren",
                9_004,
                LegacyEventBody::ChatRename {
                    id: "chat-1".to_string(),
                    title: "Renamed Chat".to_string(),
                },
            ),
        ] {
            tx.execute(
                "INSERT INTO _pending_publish (id, ts, body_json, created_at) VALUES (?1, ?2, ?3, ?2)",
                params![oid, ts, serde_json::to_string(&body).unwrap()],
            )?;
        }
        Ok(())
    })
    .unwrap();

    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(prev_b.can_commit, "blockers={:?}", prev_b.blockers);

    let com_b = commit_recovery(
        &db_b,
        &RecoveryConfirmation {
            request: req_b.clone(),
            expected_preview_fingerprint: prev_b.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(161_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    let res_b = resume_recovery(
        &db_b,
        &com_b.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(161_100),
    )
    .unwrap();
    assert_eq!(res_b.final_phase, RecoveryRunPhase::Completed);

    let proj = load_replica_state(&db_b).unwrap().project();
    assert!(!proj.books.contains_key("book-two"), "book-two must be deleted");
    assert!(!proj.highlights.contains_key("hl-on-two"), "book-two child hl-on-two must cascade");
    assert!(!proj.highlights.contains_key("hl-del"), "pending highlight.delete must delete hl-del");
    assert!(proj.collection_memberships.is_empty(), "membership removal must persist");
    assert_eq!(
        proj.collections["col-1"].name.as_deref(),
        Some("Renamed Sci-Fi")
    );
    assert_eq!(proj.chats["chat-1"].title.as_deref(), Some("Renamed Chat"));
    assert_eq!(proj.vocab_words["v-spice"].review_count, 5);

    // Repeat join MUST mint ZERO new versions and ZERO provider PUTs (and NOT double-count vocab reviews!)
    let counter_before = load_local_state(&db_b).unwrap().counter;
    let puts_before = provider.metrics().put_requests;
    let prev_repeat = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(prev_repeat.already_migrated_repeat_join);
    assert!(prev_repeat.can_commit);
    let com_repeat = commit_recovery(
        &db_b,
        &RecoveryConfirmation {
            request: req_b,
            expected_preview_fingerprint: prev_repeat.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(161_200),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(com_repeat.phase, RecoveryRunPhase::Completed);
    assert_eq!(provider.metrics().put_requests, puts_before);
    assert_eq!(load_local_state(&db_b).unwrap().counter, counter_before);
    assert_eq!(
        load_replica_state(&db_b).unwrap().project().vocab_words["v-spice"].review_count,
        5
    );

    // Negative `vocab_words.review_count` MUST fail closed with `InvalidEntityField` (never wrap/loop!)
    let (_dneg, db_neg) = new_db();
    insert_book_row(
        &db_neg,
        "book-neg",
        "Neg",
        "Auth",
        "books/book-neg.epub",
        "epub",
        "unread",
        0,
        None,
        100,
        100,
        "migration",
        None,
        None,
    );
    db_neg
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO vocab_words
                 (id, book_id, word, definition, context_sentence, context_explanation, cfi,
                  mastery, review_count, next_review_at, created_at, updated_at, updated_by_device)
                 VALUES ('v-neg', 'book-neg', 'bad', 'def', NULL, NULL, NULL,
                         'learning', -3, NULL, 100, 100, 'migration')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let neg_inv = inventory_local_library(&db_neg).unwrap();
    assert!(neg_inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::InvalidEntityField {
            entity_id,
            field,
            ..
        } if entity_id == "v-neg" && field == "review_count"
    )));
}

#[test]
fn finding_7_keep_remote_removes_tombstoned_book_restored_child_survives_and_local_only_rejects_keep_both() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let (dir, db) = new_db();
    write_device_json(dir.path(), "dev-mac-b");

    // 1. Local device has BOTH:
    //    - `book-dune` with ambiguous reading progress (65% vs 80%) on LegacyLocalCopyBack
    //      -> `KeepBothAsConflict` MUST NOT be offered and MUST be rejected if passed!
    //    - `book-deleted` edited AFTER baseline tombstone (`ts = 9_000 > 4_500`) ->
    //      resolving `deleted_vs_local_edit` with `KeepRemoteOrBaseline` MUST remove
    //      its local SQLite row AND book file on disk!
    fs::write(dir.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    fs::write(
        dir.path().join("books/book-deleted.epub"),
        epub_bytes("deleted-local-edit"),
    )
    .unwrap();
    insert_book_row(
        &db,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        65,
        Some("epubcfi(/6/12!)"),
        1_000,
        4_000,
        "dev-mac-b",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_book_row(
        &db,
        "book-deleted",
        "Edited Deleted Book",
        "Someone",
        "books/book-deleted.epub",
        "epub",
        "reading",
        10,
        None,
        1_500,
        9_000,
        "dev-mac-b",
        None,
        None,
    );

    let req_local = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev =
        preview_recovery::<SimulatedProvider>(&db, &req_local, Some(&legacy_src), None).unwrap();
    let rs_conflict = prev
        .conflicts
        .iter()
        .find(|c| c.conflict_id == "book:book-dune:reading_state")
        .expect("reading_state conflict");
    assert!(
        !rs_conflict
            .allowed_choices
            .contains(&ConflictDecisionChoice::KeepBothAsConflict),
        "LegacyLocalCopyBack must NOT offer KeepBothAsConflict"
    );

    // Passing `KeepBothAsConflict` anyway MUST be rejected!
    let cancel = CancellationToken::new();
    let mut bad_decisions = BTreeMap::new();
    bad_decisions.insert(
        "book:book-dune:reading_state".to_string(),
        ConflictDecisionChoice::KeepBothAsConflict,
    );
    bad_decisions.insert(
        "book:book-deleted:deleted_vs_local_edit".to_string(),
        ConflictDecisionChoice::KeepRemoteOrBaseline,
    );
    let reject_err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req_local.clone(),
            expected_preview_fingerprint: prev.preview_fingerprint.clone(),
            decisions: bad_decisions,
            publish_approved: false,
            now_ms: Some(170_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(reject_err, RecoveryError::InvalidDecision { .. }));

    // Now commit with valid `KeepRemoteOrBaseline` decisions -> `book-deleted`
    // row AND file are removed and stay gone after reopening the DB!
    let mut good_decisions = BTreeMap::new();
    good_decisions.insert(
        "book:book-dune:reading_state".to_string(),
        ConflictDecisionChoice::KeepRemoteOrBaseline,
    );
    good_decisions.insert(
        "book:book-deleted:deleted_vs_local_edit".to_string(),
        ConflictDecisionChoice::KeepRemoteOrBaseline,
    );
    let com = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req_local,
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: good_decisions,
            publish_approved: false,
            now_ms: Some(170_100),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(com.phase, RecoveryRunPhase::Completed);
    drop(db);
    let reopened = Db::init(dir.path()).unwrap();
    let deleted_cnt: i64 = reopened
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM books WHERE id = 'book-deleted'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(deleted_cnt, 0);
    assert!(!dir.path().join("books/book-deleted.epub").exists());

    // 2. Child tombstoned in the baseline AND subsequently restored in v2 MUST
    //    NOT be pruned from SQLite by `prune_baseline_tombstoned_children_in_tx`!
    let mut restored_src = SimulatedLegacySource::new("f7-restored-child");
    restored_src
        .insert_bytes("books/book-dune.epub", dune_bytes.clone())
        .unwrap();
    let mut rst = LegacySnapshotState::default();
    rst.books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/book-dune.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 10,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    rst.tombstones.insert(
        "highlight".to_string(),
        vec![LegacyTombstoneRow {
            id: "hl-restored".to_string(),
            ts: 1_500,
        }],
    );
    restored_src
        .insert_bytes(
            "logs/dev-a.snapshot.json",
            serde_json::to_vec(&LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX00000000000000000F7R".to_string(),
                device: "dev-a".to_string(),
                generated_at: 2_000,
                truncated_before: None,
                state: rst,
            })
            .unwrap(),
        )
        .unwrap();

    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-f7-restored-child");
    let (_da, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&restored_src), Some(&provider)).unwrap();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(171_000),
        },
        Some(&restored_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(171_100),
    )
    .unwrap();

    // Device A creates/restores `hl-restored` in v2 and publishes it!
    let active_a = load_active_destination(&db_a).unwrap().unwrap();
    crate::sync::capture::with_synced_tx(&db_a, |tx, ctx| {
        tx.execute(
            "INSERT INTO highlights
             (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-restored', 'book-dune', 'epubcfi(/6/4!/2)', 'yellow', 'Restored in v2', 'Restored quote', 171200, 171200, 'migration')",
            [],
        )?;
        ctx.record_highlight_created(
            tx,
            "hl-restored",
            "book-dune",
            "epubcfi(/6/4!/2)",
            "yellow",
            Some("Restored in v2"),
            Some("Restored quote"),
            171_200,
        )?;
        Ok(())
    })
    .unwrap();
    let tok_a = BindingToken {
        destination: dest.clone(),
        binding_epoch: active_a.binding_epoch,
    };
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(171_300),
            ..Default::default()
        },
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(171_400),
            ..Default::default()
        },
    )
    .unwrap();

    // Device B joins -> `hl-restored` MUST survive in SQLite `highlights`!
    let (_db2, db_b2) = new_db();
    let req_b2 = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_b2 = preview_recovery(&db_b2, &req_b2, None, Some(&provider)).unwrap();
    let com_b2 = commit_recovery(
        &db_b2,
        &RecoveryConfirmation {
            request: req_b2,
            expected_preview_fingerprint: prev_b2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(171_500),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_b2,
        &com_b2.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(171_600),
    )
    .unwrap();
    let restored_hl_cnt: i64 = db_b2
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM highlights WHERE id = 'hl-restored'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        restored_hl_cnt, 1,
        "v2-restored highlight must NOT be pruned against old baseline tombstone"
    );
}

#[test]
fn finding_8_missing_source_empty_join_incomplete_remote_missing_blob_and_freshness() {
    let (legacy_src, dune_bytes, _dune_cover) = build_signature_legacy_source();
    let (dir, db) = new_db();

    // 1. Missing `legacy_source` on legacy scenarios MUST block!
    let req_no_src = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_no_src = preview_recovery::<SimulatedProvider>(&db, &req_no_src, None, None).unwrap();
    assert!(!prev_no_src.can_commit);
    assert!(prev_no_src
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::MissingRequiredSource { .. })));

    // 2. `JoinExistingV2` on empty remote MUST block with `RemoteLibraryMissing`!
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-f8-empty-check");
    let req_empty_join = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_empty = preview_recovery(&db, &req_empty_join, None, Some(&provider)).unwrap();
    assert!(!prev_empty.can_commit);
    assert!(prev_empty
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::RemoteLibraryMissing { .. })));

    // 3. Migrate Device A to v2, then hide its book blob on the provider ->
    //    Device B joining MUST block BEFORE commit with `UnresolvedBookOriginals`!
    let (_da, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let cancel = CancellationToken::new();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(180_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(180_100),
    )
    .unwrap();

    let dune_blob_key =
        ObjectKey::blob(dest.library_id.clone(), Sha256Digest::from_bytes(&dune_bytes));
    provider.hide_key(dune_blob_key.clone());
    let prev_missing_blob = preview_recovery(&db, &req_empty_join, None, Some(&provider)).unwrap();
    assert!(!prev_missing_blob.can_commit);
    assert!(prev_missing_blob
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::UnresolvedBookOriginals { .. })));
    provider.reveal_key(&dune_blob_key);

    // 4. Hide a remote chunk (making writer generation incomplete) -> MUST block
    //    with `IncompleteRemoteState`!
    let chunk_key = provider
        .list_prefix(&format!("v2/libraries/{}/writers/", dest.library_id.as_str()))
        .unwrap()
        .into_iter()
        .find(|e| e.key.as_str().contains("/chunks/"))
        .expect("at least one chunk")
        .key;
    provider.hide_key(chunk_key.clone());
    let prev_incomplete = preview_recovery(&db, &req_empty_join, None, Some(&provider)).unwrap();
    assert!(!prev_incomplete.can_commit);
    assert!(prev_incomplete
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::IncompleteRemoteState { .. })));
    provider.reveal_key(&chunk_key);

    // 5. Mutating `device.json` invalidates `preview_fingerprint` cleanly!
    let prev_ok = preview_recovery(&db, &req_empty_join, None, Some(&provider)).unwrap();
    assert!(prev_ok.can_commit);
    write_device_json(dir.path(), "dev-mutated-after-preview");
    let err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_empty_join.clone(),
            expected_preview_fingerprint: prev_ok.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(180_500),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::StalePreview { .. }));

    // 6. Mutating a causal `sync_*` table ALSO invalidates `preview_fingerprint`!
    let prev_ok2 = preview_recovery(&db, &req_empty_join, None, Some(&provider)).unwrap();
    assert!(prev_ok2.can_commit);
    db.with_tx(|tx| {
        tx.execute(
            "INSERT INTO sync_collections (id, record_json, updated_at) VALUES ('c-stale', '{}', 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let err2 = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_empty_join,
            expected_preview_fingerprint: prev_ok2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(180_600),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err2, RecoveryError::StalePreview { .. }));
}

#[test]
fn finding_9_revoked_consent_observed_account_required_and_live_cancel() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-f9-consent");
    let (_dir, db) = new_db();
    let cancel = CancellationToken::new();

    // 1. `observed_account_id: None` MUST be blocked on v2 preview AND rejected on commit!
    let req_no_acct = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_no_acct =
        preview_recovery(&db, &req_no_acct, Some(&legacy_src), Some(&provider)).unwrap();
    assert!(!prev_no_acct.can_commit);
    assert!(prev_no_acct
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::AccountMismatch { .. })));
    let com_no_acct = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_no_acct,
            expected_preview_fingerprint: prev_no_acct.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(190_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(com_no_acct, RecoveryError::AccountChanged { .. }));

    // 2. Live `cancel_recovery_run` called during `AfterRollbackVerified` MUST
    //    prevent commit and keep `journal.json` in `Cancelled`!
    let req_ok = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_live = preview_recovery(&db, &req_ok, Some(&legacy_src), Some(&provider)).unwrap();
    let mut live_cancel_hook = |boundary: RecoveryBoundary, run_id: &str| {
        if boundary == RecoveryBoundary::AfterRollbackVerified {
            let phase = cancel_recovery_run(&db, run_id).unwrap();
            assert_eq!(phase, RecoveryRunPhase::Cancelled);
        }
        Ok(())
    };
    let cancel_err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_ok.clone(),
            expected_preview_fingerprint: prev_live.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(190_100),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut live_cancel_hook),
        None,
    )
    .unwrap_err();
    assert!(matches!(cancel_err, RecoveryError::Cancelled { .. }));
    assert_eq!(provider.metrics().put_requests, 0);

    // 3. Interrupt `AfterDbCommitBeforePublish` -> disconnect destination ->
    //    `resume_recovery` MUST refuse with `ConsentRevoked`, make ZERO PUTs,
    //    and NEVER rebind!
    let prev_rev = preview_recovery(&db, &req_ok, Some(&legacy_src), Some(&provider)).unwrap();
    let mut paused_run_id = String::new();
    let mut pause_hook = |boundary: RecoveryBoundary, run_id: &str| {
        if boundary == RecoveryBoundary::AfterDbCommitBeforePublish {
            paused_run_id = run_id.to_string();
            return Err("pause before publish".into());
        }
        Ok(())
    };
    let pause_err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_ok,
            expected_preview_fingerprint: prev_rev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(190_200),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        Some(&mut pause_hook),
        None,
    )
    .unwrap_err();
    assert!(matches!(
        pause_err,
        RecoveryError::InterruptedAtBoundary {
            boundary: RecoveryBoundary::AfterDbCommitBeforePublish,
            ..
        }
    ));
    assert_eq!(provider.metrics().put_requests, 0);

    // Disconnect the destination (revoking sync consent)!
    let active_dest = load_active_destination(&db).unwrap().unwrap();
    disconnect_destination(
        &db,
        &BindingToken {
            destination: dest.clone(),
            binding_epoch: active_dest.binding_epoch,
        },
    )
    .unwrap();
    assert!(load_active_destination(&db).unwrap().is_none());

    let rev_err = resume_recovery(
        &db,
        &paused_run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(190_300),
    )
    .unwrap_err();
    assert!(matches!(rev_err, RecoveryError::ConsentRevoked { .. }));
    assert_eq!(
        provider.metrics().put_requests,
        0,
        "revoked destination must make ZERO provider PUTs"
    );
    assert!(
        load_active_destination(&db).unwrap().is_none(),
        "resume_recovery must NEVER rebind a disconnected destination"
    );
}

#[test]
fn finding_10_retired_metadata_replay_truncated_wal_bad_covers_and_corrupt_books() {
    // 1. Multi-field `BookMetadataSet` (`title`, `author`, `genre`, `pages`, `file_path`)
    //    emitted at the EXACT same `(ts, device)` replays EVERY field faithfully!
    let mut meta_src = SimulatedLegacySource::new("f10-metadata-replay");
    meta_src
        .insert_bytes("books/book-meta-renamed.epub", epub_bytes("f10-meta-epub"))
        .unwrap();
    let events = [
        LegacyEvent {
            id: "01HYZX0000000000000000M001".to_string(),
            ts: 1_000,
            device: "dev-a".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookImport(LegacyBookImportPayload {
                id: "book-meta".to_string(),
                title: "Initial".to_string(),
                author: "Init Author".to_string(),
                description: None,
                cover_path: None,
                file_path: "books/book-meta.epub".to_string(),
                format: "epub".to_string(),
                genre: None,
                pages: None,
            }),
            extra: serde_json::Map::new(),
        },
        LegacyEvent {
            id: "01HYZX0000000000000000M002".to_string(),
            ts: 2_000,
            device: "dev-a".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookMetadataSet {
                book: "book-meta".to_string(),
                field: "title".to_string(),
                value: serde_json::json!("Updated Title"),
            },
            extra: serde_json::Map::new(),
        },
        LegacyEvent {
            id: "01HYZX0000000000000000M003".to_string(),
            ts: 2_000,
            device: "dev-a".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookMetadataSet {
                book: "book-meta".to_string(),
                field: "author".to_string(),
                value: serde_json::json!("Updated Author"),
            },
            extra: serde_json::Map::new(),
        },
        LegacyEvent {
            id: "01HYZX0000000000000000M004".to_string(),
            ts: 2_000,
            device: "dev-a".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookMetadataSet {
                book: "book-meta".to_string(),
                field: "genre".to_string(),
                value: serde_json::json!("History"),
            },
            extra: serde_json::Map::new(),
        },
        LegacyEvent {
            id: "01HYZX0000000000000000M005".to_string(),
            ts: 2_000,
            device: "dev-a".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookMetadataSet {
                book: "book-meta".to_string(),
                field: "pages".to_string(),
                value: serde_json::json!(320),
            },
            extra: serde_json::Map::new(),
        },
        LegacyEvent {
            id: "01HYZX0000000000000000M006".to_string(),
            ts: 2_000,
            device: "dev-a".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookMetadataSet {
                book: "book-meta".to_string(),
                field: "file_path".to_string(),
                value: serde_json::json!("books/book-meta-renamed.epub"),
            },
            extra: serde_json::Map::new(),
        },
    ];
    let log_str = events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    meta_src
        .insert_bytes("logs/dev-a.jsonl", log_str.into_bytes())
        .unwrap();

    let meta_inv = inventory_legacy_source(&meta_src).unwrap();
    assert!(
        meta_inv.unresolved.is_empty() && meta_inv.diagnostics.is_empty(),
        "unresolved={:?} diag={:?}",
        meta_inv.unresolved,
        meta_inv.diagnostics
    );
    let b = &meta_inv.library.books["book-meta"];
    assert_eq!(b.title, "Updated Title");
    assert_eq!(b.author, "Updated Author");
    assert_eq!(b.genre.as_deref(), Some("History"));
    assert_eq!(b.file_path, "books/book-meta-renamed.epub");

    // 2. Truncated `quill.db-wal` MUST fail closed with `MalformedLegacyMetadata`
    //    rather than letting SQLite silently ignore the truncated WAL!
    let wal_dir = TempDir::new().unwrap();
    let wal_db = Db::init(wal_dir.path()).unwrap();
    insert_book_row(
        &wal_db,
        "book-wal-trunc",
        "WAL Trunc",
        "Auth",
        "books/book-wal-trunc.epub",
        "epub",
        "unread",
        0,
        None,
        100,
        100,
        "dev-w",
        None,
        None,
    );
    drop(wal_db);
    // Write a valid 32-byte WAL header + truncated 10-byte partial frame!
    let mut bad_wal = vec![0u8; 42];
    bad_wal[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes()); // little-endian WAL magic
    bad_wal[4..8].copy_from_slice(&3_007_000u32.to_be_bytes()); // WAL format version
    bad_wal[8..12].copy_from_slice(&4096u32.to_be_bytes()); // page size
    fs::write(wal_dir.path().join("quill.db-wal"), &bad_wal).unwrap();
    let wal_src = DirectoryLegacySource::new(wal_dir.path().to_path_buf(), "trunc-wal-src");
    let wal_inv = inventory_legacy_source(&wal_src).unwrap();
    assert!(wal_inv.unresolved.iter().any(|u| matches!(
        u,
        UnresolvedItem::MalformedLegacyMetadata { kind, .. } if kind == "legacy_db_wal"
    )));

    // 3. Garbage EPUB/PDF stubs, malformed base64 snapshot cover, and absent
    //    explicit cover file MUST fail closed!
    let mut corrupt_src = SimulatedLegacySource::new("f10-corrupt-assets");
    corrupt_src
        .insert_bytes("books/bad-epub.epub", b"PK\x03\x04not-a-real-zip".to_vec())
        .unwrap();
    corrupt_src
        .insert_bytes("books/bad-pdf.pdf", b"%PDF-1.7\n%%EOF\n".to_vec())
        .unwrap();
    let mut cst = LegacySnapshotState::default();
    cst.books.insert(
        "bad-epub".to_string(),
        LegacyBookRow {
            title: "Bad EPUB".to_string(),
            author: "A".to_string(),
            description: None,
            cover_path: Some("covers/missing-cover.png".to_string()),
            file_path: "books/bad-epub.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 100,
            updated_at: 100,
            updated_by_device: "dev-c".to_string(),
            cover_data: Some("!!!not-valid-base64!!!".to_string()),
        },
    );
    cst.books.insert(
        "bad-pdf".to_string(),
        LegacyBookRow {
            title: "Bad PDF".to_string(),
            author: "B".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/bad-pdf.pdf".to_string(),
            genre: None,
            pages: None,
            format: "pdf".to_string(),
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 100,
            updated_at: 100,
            updated_by_device: "dev-c".to_string(),
            cover_data: None,
        },
    );
    corrupt_src
        .insert_bytes(
            "logs/dev-c.snapshot.json",
            serde_json::to_vec(&LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX00000000000000000COR".to_string(),
                device: "dev-c".to_string(),
                generated_at: 100,
                truncated_before: None,
                state: cst,
            })
            .unwrap(),
        )
        .unwrap();
    let corrupt_inv = inventory_legacy_source(&corrupt_src).unwrap();
    assert!(corrupt_inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::InvalidAssetPayload { book_id, asset_kind, .. }
            if book_id == "bad-epub" && asset_kind == "book_file"
    )));
    assert!(corrupt_inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::InvalidAssetPayload { book_id, asset_kind, .. }
            if book_id == "bad-pdf" && asset_kind == "book_file"
    )));
    assert!(corrupt_inv.diagnostics.iter().any(|d| matches!(
        d,
        RecoveryDiagnostic::InvalidAssetPayload { book_id, asset_kind, .. }
            if book_id == "bad-epub" && asset_kind == "cover"
    )));
    assert!(corrupt_inv.unresolved.iter().any(|u| matches!(
        u,
        UnresolvedItem::UnavailableCoverOriginal { book_id, .. } if book_id == "bad-epub"
    )));

    // 4. Verify our synthetic EPUB and PDF helpers are genuinely readable by
    //    `epub::doc::EpubDoc` and `lopdf::Document`!
    let valid_epub = epub_bytes("real-reader-check");
    let epub_doc = epub::doc::EpubDoc::from_reader(std::io::Cursor::new(&valid_epub))
        .expect("synthetic EPUB must parse via epub::doc::EpubDoc");
    assert!(epub_doc.get_num_chapters() >= 1);
    let valid_pdf = pdf_bytes("real-reader-check");
    let pdf_doc = lopdf::Document::load_mem(&valid_pdf)
        .expect("synthetic PDF must parse via lopdf::Document");
    assert_eq!(pdf_doc.get_pages().len(), 1);
}

// -----------------------------------------------------------------------------
// 12. Round-3 bounded-refusal & safety regression suite (Findings 1–8)
// -----------------------------------------------------------------------------

#[test]
fn r3_finding_1_extra_decisions_rejected_and_m2_deleted_book_highlight_resurrected() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let (dir, db) = new_db();
    let cancel = CancellationToken::new();

    // 1. Local-only book X absent from legacy source (no preview conflict!).
    //    Fabricating an extra decision `book:book-x:deleted_vs_local_edit=KeepRemoteOrBaseline`
    //    MUST be rejected with `InvalidDecision` and MUST NOT delete book X's row or bytes!
    let x_bytes = epub_bytes("local-only-book-x");
    fs::write(dir.path().join("books/book-x.epub"), &x_bytes).unwrap();
    insert_book_row(
        &db,
        "book-x",
        "Local Only X",
        "Author X",
        "books/book-x.epub",
        "epub",
        "reading",
        15,
        None,
        1_000,
        1_000,
        "migration",
        None,
        None,
    );
    let req_local = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req_local, Some(&legacy_src), None).unwrap();
    assert!(prev.can_commit);
    assert_eq!(prev.counts.conflicts_requiring_decision, 0);

    let mut fabricated = BTreeMap::new();
    fabricated.insert(
        "book:book-x:deleted_vs_local_edit".to_string(),
        ConflictDecisionChoice::KeepRemoteOrBaseline,
    );
    let err = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req_local,
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: fabricated,
            publish_approved: false,
            now_ms: Some(200_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::InvalidDecision { .. }));
    assert_eq!(fs::read(dir.path().join("books/book-x.epub")).unwrap(), x_bytes);
    let x_cnt: i64 = db
        .reader()
        .query_row("SELECT COUNT(*) FROM books WHERE id = 'book-x'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(x_cnt, 1);

    // 2. Actual M2-deleted highlight AND actual M2-deleted book resolved with
    //    `KeepLocalAsNewEdit` MUST resurrect both in `ReplicaState` and SQLite!
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-r3-f1-resurrect");
    let (_da, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(201_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(201_100),
    )
    .unwrap();

    // Device A deletes `hl-shared` in v2 AND publishes Gen 2!
    let active_a = load_active_destination(&db_a).unwrap().unwrap();
    crate::sync::capture::with_synced_tx(&db_a, |tx, ctx| {
        tx.execute("DELETE FROM highlights WHERE id = 'hl-shared'", [])?;
        ctx.record_highlight_deleted(tx, "hl-shared")?;
        Ok(())
    })
    .unwrap();
    let tok_a = BindingToken {
        destination: dest.clone(),
        binding_epoch: active_a.binding_epoch,
    };
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(201_200),
            ..Default::default()
        },
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(201_300),
            ..Default::default()
        },
    )
    .unwrap();

    // Device B has `book-dune` + an edited `hl-shared` (matching anchors, newer
    // note) -> joins v2 and chooses `KeepLocalAsNewEdit` for `hl-shared`!
    let (dir_b, db_b) = new_db();
    write_device_json(dir_b.path(), "dev-mac-b");
    fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db_b,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        80,
        Some("epubcfi(/6/16!/4/2)"),
        1_000,
        5_000,
        "dev-mac-a",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_highlight_row(
        &db_b,
        "hl-shared",
        "book-dune",
        "epubcfi(/6/4!/2,/1:0,/1:12)",
        "blue",
        Some("Edited offline after v2 delete"),
        Some("I must not fear"),
        2_500,
        9_000,
        "dev-mac-b",
    );
    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
    assert!(prev_b.can_commit, "blockers={:?}", prev_b.blockers);
    assert!(prev_b.conflicts.iter().any(|c| {
        c.conflict_id == "highlight:hl-shared:deleted_vs_local_edit"
            && c.allowed_choices
                .contains(&ConflictDecisionChoice::KeepLocalAsNewEdit)
    }));
    let mut dec_b = BTreeMap::new();
    dec_b.insert(
        "highlight:hl-shared:deleted_vs_local_edit".to_string(),
        ConflictDecisionChoice::KeepLocalAsNewEdit,
    );
    let com_b = commit_recovery(
        &db_b,
        &RecoveryConfirmation {
            request: req_b,
            expected_preview_fingerprint: prev_b.preview_fingerprint,
            decisions: dec_b,
            publish_approved: true,
            now_ms: Some(201_400),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_b,
        &com_b.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(201_500),
    )
    .unwrap();

    let proj_b = load_replica_state(&db_b).unwrap().project();
    assert_eq!(
        proj_b.highlights["hl-shared"].note.as_deref(),
        Some("Edited offline after v2 delete")
    );
    assert_eq!(proj_b.highlights["hl-shared"].color.as_deref(), Some("blue"));
    let sql_note: Option<String> = db_b
        .reader()
        .query_row(
            "SELECT note FROM highlights WHERE id = 'hl-shared'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sql_note.as_deref(), Some("Edited offline after v2 delete"));
}

#[test]
fn r3_finding_2_rollback_crash_before_db_restore_and_discovery_without_saved_run_id() {
    let (legacy_src, _dune_bytes, _) = build_signature_legacy_source();
    let (dir, db) = new_db();
    let cancel = CancellationToken::new();

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    let com = commit_recovery::<SimulatedProvider>(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(210_000),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert!(dir.path().join("books/book-dune.epub").exists());

    // 1. Crash AFTER writing `RollingBack` to journal and BEFORE SQLite restore!
    let mut before_db_hook = |b: RollbackBoundary, _rid: &str| {
        if b == RollbackBoundary::BeforeDbRestore {
            return Err("crash after RollingBack persisted, before SQLite restore".into());
        }
        Ok(())
    };
    let err1 = rollback_recovery_run_with_hook(&db, &com.run_id, Some(&mut before_db_hook))
        .unwrap_err();
    assert!(matches!(
        err1,
        RecoveryError::RollbackInterruptedAtBoundary {
            boundary: RollbackBoundary::BeforeDbRestore,
            ..
        }
    ));
    drop(db);

    // Reopen with NO saved run_id -> `detect_local_evidence` MUST discover the
    // `RollingBack` run, and `resume_recovery` MUST execute SQLite restore AND
    // remove installed files so committed DB rows do NOT remain!
    let reopened = Db::init(dir.path()).unwrap();
    let ev = detect_local_evidence(&reopened).unwrap();
    assert_eq!(ev.incomplete_recovery_run_ids, vec![com.run_id.clone()]);
    let res1 = resume_recovery::<SimulatedProvider>(
        &reopened,
        &ev.incomplete_recovery_run_ids[0],
        None,
        PublicationRuntimeMode::OfflineSimulator,
        None,
        Some(210_100),
    )
    .unwrap();
    assert_eq!(res1.previous_phase, RecoveryRunPhase::RollingBack);
    assert_eq!(res1.final_phase, RecoveryRunPhase::RolledBack);
    let remaining_books: i64 = reopened
        .reader()
        .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining_books, 0, "committed DB rows MUST be restored away");
    assert!(!dir.path().join("books/book-dune.epub").exists());

    // 2. Now commit again and crash AFTER SQLite restore (which deletes the
    //    `sync_recovery_runs` row!) and BEFORE file restoration -> reopen with
    //    NO saved run_id -> `detect_local_evidence` MUST STILL discover the
    //    `RollingBack` disk journal and finish file restoration!
    let prev2 =
        preview_recovery::<SimulatedProvider>(&reopened, &req, Some(&legacy_src), None).unwrap();
    let com2 = commit_recovery::<SimulatedProvider>(
        &reopened,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: prev2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(210_200),
        },
        Some(&legacy_src),
        None,
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    let mut after_db_hook = |b: RollbackBoundary, _rid: &str| {
        if b == RollbackBoundary::AfterDbRestoreBeforeFileRestore {
            return Err("crash after SQLite restore, before file restore".into());
        }
        Ok(())
    };
    let err2 = rollback_recovery_run_with_hook(&reopened, &com2.run_id, Some(&mut after_db_hook))
        .unwrap_err();
    assert!(matches!(
        err2,
        RecoveryError::RollbackInterruptedAtBoundary {
            boundary: RollbackBoundary::AfterDbRestoreBeforeFileRestore,
            ..
        }
    ));
    drop(reopened);

    let reopened2 = Db::init(dir.path()).unwrap();
    let ev2 = detect_local_evidence(&reopened2).unwrap();
    assert_eq!(ev2.incomplete_recovery_run_ids, vec![com2.run_id]);
    let res2 = resume_recovery::<SimulatedProvider>(
        &reopened2,
        &ev2.incomplete_recovery_run_ids[0],
        None,
        PublicationRuntimeMode::OfflineSimulator,
        None,
        Some(210_300),
    )
    .unwrap();
    assert_eq!(res2.final_phase, RecoveryRunPhase::RolledBack);
    assert!(!dir.path().join("books/book-dune.epub").exists());
    assert!(detect_local_evidence(&reopened2)
        .unwrap()
        .incomplete_recovery_run_ids
        .is_empty());
}

#[test]
fn r3_finding_3_stale_rollback_guards_paused_mcp_settings_files_and_rotates_v2_writer() {
    let (legacy_src, _dune_bytes, _) = build_signature_legacy_source();
    let cancel = CancellationToken::new();
    let req_local = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // (a) Local-only interrupted AFTER DB commit -> MCP inserts highlight ->
    //     `resume_recovery` completes -> `rollback_recovery_run` MUST refuse
    //     (NOT absorb the MCP highlight into fingerprint!) and retain backup!
    {
        let (dir, db) = new_db();
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req_local, Some(&legacy_src), None).unwrap();
        let mut paused_id = String::new();
        let mut pause_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                paused_id = rid.to_string();
                return Err("pause local-only after DB commit".into());
            }
            Ok(())
        };
        let _ = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_local.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(220_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut pause_hook),
            None,
        )
        .unwrap_err();

        // External MCP edit arrives while paused!
        let mcp_conn = Connection::open(dir.path().join("quill.db")).unwrap();
        mcp_conn
            .execute(
                "INSERT INTO highlights
                 (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
                 VALUES ('hl-paused-mcp', 'book-dune', 'epubcfi(/6/8!)', 'green', 'Paused MCP note', NULL, 220050, 220050, 'migration')",
                [],
            )
            .unwrap();
        drop(mcp_conn);

        let res = resume_recovery::<SimulatedProvider>(
            &db,
            &paused_id,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(220_100),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::Completed);

        let rb_err = rollback_recovery_run(&db, &paused_id).unwrap_err();
        assert!(matches!(rb_err, RecoveryError::RollbackRejectedStale { .. }));
        // Backup is retained AND MCP highlight is preserved!
        assert!(dir
            .path()
            .join(RECOVERY_RUNS_REL_DIR)
            .join(&paused_id)
            .join("rollback/manifest.json")
            .exists());
        let cnt: i64 = db
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM highlights WHERE id = 'hl-paused-mcp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 1);
    }

    // (b) After clean completion, changing `settings` table OR modifying an
    //     existing backed-up book file on disk MUST reject rollback and preserve
    //     BOTH the edited setting/file bytes AND the verified backup!
    {
        let (dir, db) = new_db();
        let pre_bytes = epub_bytes("pre-existing-local-book");
        fs::write(dir.path().join("books/pre.epub"), &pre_bytes).unwrap();
        insert_book_row(
            &db,
            "pre-book",
            "Pre",
            "Auth",
            "books/pre.epub",
            "epub",
            "unread",
            0,
            None,
            100,
            100,
            "migration",
            None,
            None,
        );
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req_local, Some(&legacy_src), None).unwrap();
        let com = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_local.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(221_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        // Change `settings` table!
        db.with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('theme', '\"dark\"')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let err_settings = rollback_recovery_run(&db, &com.run_id).unwrap_err();
        assert!(matches!(
            err_settings,
            RecoveryError::RollbackRejectedStale { .. }
        ));
        let theme: String = db
            .reader()
            .query_row("SELECT value FROM settings WHERE key = 'theme'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(theme, "\"dark\"");

        // Now revert setting, mutate existing backed-up book file bytes on disk!
        db.with_tx(|tx| {
            tx.execute("DELETE FROM settings WHERE key = 'theme'", [])?;
            Ok(())
        })
        .unwrap();
        let edited_bytes = epub_bytes("pre-existing-edited-after-commit");
        fs::write(dir.path().join("books/pre.epub"), &edited_bytes).unwrap();
        let err_file = rollback_recovery_run(&db, &com.run_id).unwrap_err();
        assert!(matches!(
            err_file,
            RecoveryError::RollbackRejectedStale { .. }
        ));
        assert_eq!(fs::read(dir.path().join("books/pre.epub")).unwrap(), edited_bytes);
        assert!(dir.path().join(&com.rollback_rel_dir).join("manifest.json").exists());
    }

    // (c) Rolling back an unchanged published v2 run rotates `writer_id` so a
    //     subsequent rejoin publishes cleanly under a fresh writer with ZERO
    //     occupied-key conflicts!
    {
        let mut provider = SimulatedProvider::new();
        let dest = dest_key("acct-1", "lib-r3-f3-writer-rot");
        let (_dir, db) = new_db();
        let req_v2 = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db, &req_v2, Some(&legacy_src), Some(&provider)).unwrap();
        let com = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req_v2,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(222_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db,
            &com.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(222_100),
        )
        .unwrap();

        let old_writer = load_local_state(&db).unwrap().writer_id;
        rollback_recovery_run(&db, &com.run_id).unwrap();
        let new_writer = load_local_state(&db).unwrap().writer_id;
        assert_ne!(new_writer, old_writer);

        // Rejoin same v2 destination and add a highlight -> publishes under `new_writer` cleanly!
        let req_join = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_j = preview_recovery(&db, &req_join, None, Some(&provider)).unwrap();
        let com_j = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req_join,
                expected_preview_fingerprint: prev_j.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(222_200),
            },
            None,
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        let res_j = resume_recovery(
            &db,
            &com_j.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(222_300),
        )
        .unwrap();
        assert_eq!(res_j.final_phase, RecoveryRunPhase::Completed);
    }
}

#[test]
fn r3_finding_4_pending_ops_bounded_refusal_repeat_join_tombstones_and_vocab_reviews() {
    let mut legacy_src = SimulatedLegacySource::new("r3-f4-legacy");
    let dune = epub_bytes("r3-f4-dune");
    let cov = png_bytes("r3-f4-cov");
    legacy_src.insert_bytes("books/book-dune.epub", dune.clone()).unwrap();
    legacy_src.insert_bytes("covers/book-dune.img", cov.clone()).unwrap();
    let mut st = LegacySnapshotState::default();
    st.books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: None,
            cover_path: Some("covers/book-dune.img".to_string()),
            file_path: "books/book-dune.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 50,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    st.vocab_words.insert(
        "v-spice".to_string(),
        LegacyVocabRow {
            book_id: "book-dune".to_string(),
            word: "melange".to_string(),
            definition: "the spice".to_string(),
            context_sentence: None,
            context_explanation: None,
            cfi: None,
            mastery: "learning".to_string(),
            review_count: 2,
            next_review_at: Some(5_000),
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    legacy_src
        .insert_snapshot(
            "dev-a",
            &LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX0000000000000000R3F4".to_string(),
                device: "dev-a".to_string(),
                generated_at: 5_000,
                truncated_before: None,
                state: st,
            },
        )
        .unwrap();

    // Device A migrates legacy -> v2, then makes v2 edits:
    // - Adds brand-new highlight `hl-v2-new` on `book-dune`
    // - Updates `book-dune` title to `"Dune (v2)"`
    // - Reviews `v-spice` once (+1 -> remote total = 3!)
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-r3-f4");
    let (_da, db_a) = new_db();
    let cancel = CancellationToken::new();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(230_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(230_100),
    )
    .unwrap();

    let active_a = load_active_destination(&db_a).unwrap().unwrap();
    crate::sync::capture::with_synced_tx(&db_a, |tx, ctx| {
        tx.execute(
            "INSERT INTO highlights
             (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES ('hl-v2-new', 'book-dune', 'epubcfi(/6/9!)', 'yellow', 'Written in v2', NULL, 230200, 230200, 'migration')",
            [],
        )?;
        ctx.record_highlight_created(
            tx,
            "hl-v2-new",
            "book-dune",
            "epubcfi(/6/9!)",
            "yellow",
            Some("Written in v2"),
            None,
            230_200,
        )?;
        tx.execute(
            "UPDATE books SET title = 'Dune (v2)' WHERE id = 'book-dune'",
            [],
        )?;
        ctx.record_book_title(tx, "book-dune", "Dune (v2)".to_string())?;
        tx.execute(
            "UPDATE vocab_words SET review_count = 3 WHERE id = 'v-spice'",
            [],
        )?;
        ctx.record_vocab_reviewed(
            tx,
            "v-spice",
            crate::sync::merge::VocabMastery::Learning,
            Some(5_000),
        )?;
        Ok(())
    })
    .unwrap();
    let tok_a = BindingToken {
        destination: dest.clone(),
        binding_epoch: active_a.binding_epoch,
    };
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(230_300),
            ..Default::default()
        },
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(230_400),
            ..Default::default()
        },
    )
    .unwrap();

    let req_join = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // (a) Offline device with pending `book.delete` joining v2 that now has
    //     `hl-v2-new` MUST hit bounded refusal (`UnverifiableLegacyOperation`),
    //     zero PUTs, zero overwrites!
    let puts_before = provider.metrics().put_requests;
    let (_d_del, db_del) = new_db();
    db_del
        .with_tx(|tx| {
            let body = LegacyEventBody::BookDelete {
                id: "book-dune".to_string(),
            };
            tx.execute(
                "INSERT INTO _pending_publish (id, ts, body_json, created_at) VALUES ('ob-del', 6000, ?1, 6000)",
                params![serde_json::to_string(&body).unwrap()],
            )?;
            Ok(())
        })
        .unwrap();
    let prev_del = preview_recovery(&db_del, &req_join, None, Some(&provider)).unwrap();
    assert!(!prev_del.can_commit);
    assert!(prev_del.blockers.iter().any(|b| matches!(
        b,
        RecoveryBlocker::UnverifiableLegacyOperation { entity_id, .. } if entity_id == "book-dune"
    )));
    assert_eq!(provider.metrics().put_requests, puts_before);

    // (b) Offline device with unobserved `_tombstones` ts <= baseline_max_ts (3000 <= 5000)
    //     MUST hit bounded refusal (`UnverifiableLegacyOperation`) rather than silently dropping!
    let (_d_old, db_old) = new_db();
    db_old
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO _tombstones (entity, id, ts) VALUES ('book', 'book-dune', 3000)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let prev_old = preview_recovery(&db_old, &req_join, None, Some(&provider)).unwrap();
    assert!(!prev_old.can_commit);
    assert!(prev_old.blockers.iter().any(|b| matches!(
        b,
        RecoveryBlocker::UnverifiableLegacyOperation { entity_id, .. } if entity_id == "book-dune"
    )));

    // (c) Offline device with pending `book.metadata.set` title conflicts with
    //     v2's `"Dune (v2)"` -> bounded refusal (`UnverifiableLegacyOperation`)!
    let (d_sc, db_sc) = new_db();
    fs::write(d_sc.path().join("books/book-dune.epub"), &dune).unwrap();
    insert_book_row(
        &db_sc,
        "book-dune",
        "Dune (Legacy Pending)",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        50,
        None,
        1_000,
        6_000,
        "dev-b",
        Some("covers/book-dune.img"),
        Some(&cov),
    );
    db_sc
        .with_tx(|tx| {
            let body = LegacyEventBody::BookMetadataSet {
                book: "book-dune".to_string(),
                field: "title".to_string(),
                value: serde_json::json!("Dune (Legacy Pending)"),
            };
            tx.execute(
                "INSERT INTO _pending_publish (id, ts, body_json, created_at) VALUES ('ob-meta', 6000, ?1, 6000)",
                params![serde_json::to_string(&body).unwrap()],
            )?;
            Ok(())
        })
        .unwrap();
    let prev_sc = preview_recovery(&db_sc, &req_join, None, Some(&provider)).unwrap();
    assert!(!prev_sc.can_commit);
    assert!(prev_sc.blockers.iter().any(|b| matches!(
        b,
        RecoveryBlocker::UnverifiableLegacyOperation { entity_id, .. } if entity_id == "book-dune"
    )));

    // (d) Vocab independent reviews: baseline=2, remote=3 (+1), proven local=5 (+3)
    //     MUST converge to `6` (NEVER silently `5`), AND repeat join stays `6`
    //     with ZERO PUTs and does NOT replay leftover legacy `_pending_publish`!
    let (d_voc, db_voc) = new_db();
    write_device_json(d_voc.path(), "dev-a");
    fs::write(d_voc.path().join("books/book-dune.epub"), &dune).unwrap();
    insert_book_row(
        &db_voc,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        50,
        None,
        1_000,
        2_000,
        "dev-a",
        Some("covers/book-dune.img"),
        Some(&cov),
    );
    db_voc
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO vocab_words
                 (id, book_id, word, definition, context_sentence, context_explanation, cfi,
                  mastery, review_count, next_review_at, created_at, updated_at, updated_by_device)
                 VALUES ('v-spice', 'book-dune', 'melange', 'the spice', NULL, NULL, NULL,
                         'learning', 5, 5000, 1000, 9000, 'dev-a')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let prev_voc = preview_recovery(&db_voc, &req_join, None, Some(&provider)).unwrap();
    assert!(prev_voc.can_commit, "blockers={:?}", prev_voc.blockers);
    let com_voc = commit_recovery(
        &db_voc,
        &RecoveryConfirmation {
            request: req_join.clone(),
            expected_preview_fingerprint: prev_voc.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(231_000),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_voc,
        &com_voc.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(231_100),
    )
    .unwrap();
    assert_eq!(
        load_replica_state(&db_voc).unwrap().project().vocab_words["v-spice"].review_count,
        6,
        "baseline 2 + remote (+1 = 3) + proven local (+3 = 5) MUST equal 6"
    );

    // Inject a stale pre-migration `_pending_publish` delete on the ALREADY-ACTIVE
    // v2 replica and run a repeat join -> MUST NOT replay it and MUST make 0 PUTs!
    db_voc
        .with_tx(|tx| {
            let body = LegacyEventBody::HighlightDelete {
                id: "hl-v2-new".to_string(),
            };
            tx.execute(
                "INSERT INTO _pending_publish (id, ts, body_json, created_at) VALUES ('stale-pre-mig', 1000, ?1, 1000)",
                params![serde_json::to_string(&body).unwrap()],
            )?;
            Ok(())
        })
        .unwrap();
    let puts_repeat = provider.metrics().put_requests;
    let prev_rep = preview_recovery(&db_voc, &req_join, None, Some(&provider)).unwrap();
    assert!(prev_rep.can_commit);
    let com_rep = commit_recovery(
        &db_voc,
        &RecoveryConfirmation {
            request: req_join,
            expected_preview_fingerprint: prev_rep.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(231_200),
        },
        None,
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(com_rep.phase, RecoveryRunPhase::Completed);
    assert_eq!(provider.metrics().put_requests, puts_repeat);
    let proj_rep = load_replica_state(&db_voc).unwrap().project();
    assert!(proj_rep.highlights.contains_key("hl-v2-new"));
    assert_eq!(proj_rep.vocab_words["v-spice"].review_count, 6);
}

#[test]
fn r3_finding_5_unobserved_deleted_book_children_post_m1_tombstoned_highlight_and_replay_anchor() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let (dir, db) = new_db();
    write_device_json(dir.path(), "dev-mac-b");

    // (a) `book-deleted` (tombstoned at ts=4500 in legacy) carries an UNOBSERVED
    //     offline highlight AND chat created BEFORE deletion (ts=3000 < 4500)
    //     with NO `_pending_publish` entry! MUST NOT be silently suppressed!
    fs::write(dir.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    fs::write(
        dir.path().join("books/book-deleted.epub"),
        epub_bytes("deleted-with-offline-child"),
    )
    .unwrap();
    insert_book_row(
        &db,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        80,
        Some("epubcfi(/6/16!/4/2)"),
        1_000,
        5_000,
        "dev-mac-a",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_book_row(
        &db,
        "book-deleted",
        "Temporary Draft",
        "Someone",
        "books/book-deleted.epub",
        "epub",
        "unread",
        0,
        None,
        1_500,
        1_500,
        "dev-mac-b",
        None,
        None,
    );
    insert_highlight_row(
        &db,
        "hl-unobserved-before-del",
        "book-deleted",
        "epubcfi(/6/2!/2)",
        "yellow",
        Some("Created offline before another device deleted book"),
        None,
        3_000,
        3_000,
        "dev-mac-b",
    );

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
    assert!(
        !prev.suppressed_deleted_book_ids.contains(&"book-deleted".to_string()),
        "book with unobserved offline child created before deletion MUST NOT be silently suppressed"
    );
    assert!(prev.conflicts.iter().any(|c| {
        c.conflict_id == "book:book-deleted:deleted_vs_local_edit" && c.requires_decision
    }));

    // (b) Individually tombstoned highlight with post-M1 edited note (NO outbox!)
    //     MUST NOT be treated as covered stale!
    let mut tomb_hl_src = SimulatedLegacySource::new("r3-f5-tomb-hl");
    tomb_hl_src
        .insert_bytes("books/book-dune.epub", dune_bytes.clone())
        .unwrap();
    let mut tst = LegacySnapshotState::default();
    tst.books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/book-dune.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 80,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 2_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    tst.tombstones.insert(
        "highlight".to_string(),
        vec![LegacyTombstoneRow {
            id: "hl-indiv-del".to_string(),
            ts: 3_000,
        }],
    );
    tomb_hl_src
        .insert_snapshot(
            "dev-a",
            &LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX0000000000000000F5TH".to_string(),
                device: "dev-a".to_string(),
                generated_at: 4_000,
                truncated_before: None,
                state: tst,
            },
        )
        .unwrap();
    let (d_hl, db_hl) = new_db();
    fs::write(d_hl.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    insert_book_row(
        &db_hl,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        80,
        None,
        1_000,
        2_000,
        "dev-a",
        None,
        None,
    );
    insert_highlight_row(
        &db_hl,
        "hl-indiv-del",
        "book-dune",
        "epubcfi(/6/4!)",
        "yellow",
        Some("Post-M1 edited note without outbox"),
        None,
        2_000,
        9_000,
        "migration",
    );
    let prev_hl =
        preview_recovery::<SimulatedProvider>(&db_hl, &req, Some(&tomb_hl_src), None).unwrap();
    assert!(prev_hl.conflicts.iter().any(|c| {
        c.conflict_id == "highlight:hl-indiv-del:deleted_vs_local_edit" && c.requires_decision
    }));

    // (c) Legacy event replay: `HighlightAdd` with same ID and DIFFERENT
    //     `book_id`/`cfi_range` followed by `HighlightNoteSet` MUST fail closed
    //     with `MalformedLegacyEvent` (never silently ignore and misapply note)!
    let mut anchor_src = SimulatedLegacySource::new("r3-f5-replay-anchor");
    anchor_src
        .insert_bytes("books/book-dune.epub", dune_bytes)
        .unwrap();
    let mut ast = LegacySnapshotState::default();
    ast.books.insert(
        "book-dune".to_string(),
        LegacyBookRow {
            title: "Dune".to_string(),
            author: "Frank Herbert".to_string(),
            description: None,
            cover_path: None,
            file_path: "books/book-dune.epub".to_string(),
            genre: None,
            pages: None,
            format: "epub".to_string(),
            status: "reading".to_string(),
            progress: 10,
            current_cfi: None,
            created_at: 1_000,
            updated_at: 1_000,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    ast.highlights.insert(
        "hl-collide".to_string(),
        LegacyHighlightRow {
            book_id: "book-dune".to_string(),
            cfi_range: "epubcfi(/6/2!)".to_string(),
            color: "yellow".to_string(),
            note: Some("Original note".to_string()),
            text_content: None,
            created_at: 1_000,
            updated_at: 1_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    anchor_src
        .insert_snapshot(
            "dev-a",
            &LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                id: "01HYZX0000000000000000F5AN".to_string(),
                device: "dev-a".to_string(),
                generated_at: 1_000,
                truncated_before: None,
                state: ast,
            },
        )
        .unwrap();
    anchor_src
        .insert_log_events(
            "dev-b",
            &[
                LegacyEvent {
                    id: "01HYZX0000000000000000F5E1".to_string(),
                    ts: 1_500,
                    device: "dev-b".to_string(),
                    v: LEGACY_EVENT_SCHEMA_VERSION,
                    body: LegacyEventBody::HighlightAdd(LegacyHighlightPayload {
                        id: "hl-collide".to_string(),
                        book_id: "book-dune".to_string(),
                        cfi_range: "epubcfi(/6/99!)".to_string(), // DIFFERENT locator!
                        color: "blue".to_string(),
                        note: None,
                        text_content: None,
                    }),
                    extra: serde_json::Map::new(),
                },
                LegacyEvent {
                    id: "01HYZX0000000000000000F5E2".to_string(),
                    ts: 2_000,
                    device: "dev-b".to_string(),
                    v: LEGACY_EVENT_SCHEMA_VERSION,
                    body: LegacyEventBody::HighlightNoteSet {
                        id: "hl-collide".to_string(),
                        note: Some("Would overwrite wrong highlight!".to_string()),
                    },
                    extra: serde_json::Map::new(),
                },
            ],
        )
        .unwrap();
    let inv = inventory_legacy_source(&anchor_src).unwrap();
    assert!(inv.unresolved.iter().any(|u| matches!(
        u,
        UnresolvedItem::MalformedLegacyEvent { event_id, .. } if event_id == "01HYZX0000000000000000F5E1"
    )));
}

#[test]
fn r3_finding_6_mid_commit_disconnect_cancel_and_live_account_switch() {
    let (legacy_src, _, _) = build_signature_legacy_source();
    let dest = dest_key("acct-1", "lib-r3-f6-consent");
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // (a) `disconnect_destination` called INSIDE `AfterDbCommitBeforePublish`
    //     returning `Ok(())` MUST stop BEFORE the first PUT (`ConsentRevoked`,
    //     0 PUTs) and leave the run `Cancelled` so `resume_recovery` makes 0 PUTs!
    {
        let mut provider = SimulatedProvider::new();
        let (_dir, db) = new_db();
        let cancel = CancellationToken::new();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut seen_run_id = String::new();
        let mut disc_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                seen_run_id = rid.to_string();
                let active = load_active_destination(&db).unwrap().unwrap();
                disconnect_destination(
                    &db,
                    &BindingToken {
                        destination: dest.clone(),
                        binding_epoch: active.binding_epoch,
                    },
                )
                .unwrap();
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(240_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut disc_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::ConsentRevoked { .. }));
        assert_eq!(provider.metrics().put_requests, 0);

        let res = resume_recovery(
            &db,
            &seen_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(240_100),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::Cancelled);
        assert_eq!(provider.metrics().put_requests, 0);
    }

    // (b) `cancel.cancel()` triggered INSIDE `AfterDbCommitBeforePublish` MUST
    //     durably disconnect the matching binding AND persist `Cancelled` so
    //     neither `resume_recovery` NOR ordinary M3 `publish_cycle`/`reconcile`
    //     after restart can upload, while safe rollback stays available!
    {
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut seen_run_id = String::new();
        let mut cancel_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                seen_run_id = rid.to_string();
                cancel_clone.cancel();
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(241_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut cancel_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::Cancelled { .. }));
        assert_eq!(provider.metrics().put_requests, 0);

        // Simulate full restart & reopen!
        drop(db);
        let db = Db::init(dir.path()).unwrap();
        assert!(
            load_active_destination(&db).unwrap().is_none(),
            "cancelled pre-publish binding must be durably disconnected"
        );
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(
            publish_cycle(
                &db,
                &stale_tok,
                PublicationRuntimeMode::OfflineSimulator,
                &mut provider
            )
            .is_err(),
            "ordinary M3 publish_cycle after restart must refuse disconnected binding"
        );
        assert!(
            reconcile(
                &db,
                &stale_tok,
                PublicationRuntimeMode::OfflineSimulator,
                &mut provider,
                ReconcileTrigger::Manual,
                &ReconcileOptions {
                    observed_account_id: Some("acct-1".to_string()),
                    now_ms: Some(241_050),
                    ..Default::default()
                },
            )
            .is_err(),
            "ordinary M3 reconcile after restart must refuse disconnected binding"
        );
        assert_eq!(provider.metrics().put_requests, 0);

        let res = resume_recovery(
            &db,
            &seen_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(241_100),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::Cancelled);
        assert_eq!(provider.metrics().put_requests, 0);

        // Safe rollback of the unchanged committed-then-cancelled run MUST succeed!
        rollback_recovery_run(&db, &seen_run_id).unwrap();
        assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
        assert!(load_active_destination(&db).unwrap().is_none());
        let cnt: i64 = db
            .reader()
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 0);
        assert!(!dir.path().join("books/book-dune.epub").exists());
    }

    // (c) LIVE account switch detected via `SharedAccountObserver` INSIDE
    //     `AfterRollbackVerified` while `confirmation.request.observed_account_id`
    //     still holds the frozen `"acct-1"`!
    {
        let mut provider = SimulatedProvider::new();
        let (_dir, db) = new_db();
        let cancel = CancellationToken::new();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let obs_switch = obs.clone();
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut switch_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterRollbackVerified {
                obs_switch.set(Some("acct-other".to_string()));
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(242_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut switch_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::AccountChanged { .. }));
        assert_eq!(provider.metrics().put_requests, 0);
    }

    // (d) LIVE account switch INSIDE `AfterDbCommitBeforePublish` MUST durably
    //     pause the matching binding (`paused_account_mismatch`, `is_active = 0`)
    //     so ordinary M3 publication after restart fails closed with zero PUTs,
    //     AND safe rollback of the unchanged run succeeds!
    {
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let obs_switch = obs.clone();
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut seen_run_id = String::new();
        let mut switch_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                seen_run_id = rid.to_string();
                obs_switch.set(Some("acct-switched".to_string()));
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(243_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut switch_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::AccountChanged { .. }));
        assert_eq!(provider.metrics().put_requests, 0);

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        assert!(load_active_destination(&db).unwrap().is_none());
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(publish_cycle(
            &db,
            &stale_tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider
        )
        .is_err());
        assert_eq!(provider.metrics().put_requests, 0);

        rollback_recovery_run(&db, &seen_run_id).unwrap();
        assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
        assert!(!dir.path().join("books/book-dune.epub").exists());
    }

    // (e) (R5 Finding 3) Interrupt at `AfterDbCommitBeforePublish`, remove
    //     `rollback/manifest.json` so rollback backup is unavailable, then
    //     call `resume_recovery` with a DIFFERENT account -> MUST return
    //     `AccountChanged` AND still durably pause the approved binding so
    //     neither ordinary `publish_cycle` nor `resume_recovery` can PUT after
    //     reopening!
    {
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut pause_pre_pub = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                Err("pause before publish".to_string())
            } else {
                Ok(())
            }
        };
        let paused_run_id = match commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(244_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut pause_pre_pub),
            None,
        )
        .unwrap_err()
        {
            RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
            other => panic!("unexpected: {other:?}"),
        };
        // Make rollback manifest unavailable!
        let rb_manifest = dir
            .path()
            .join(format!(".sync-recovery/runs/{paused_run_id}/rollback/manifest.json"));
        fs::remove_file(&rb_manifest).unwrap();

        let err = resume_recovery(
            &db,
            &paused_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-different"),
            Some(244_100),
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::AccountChanged { .. }));
        assert_eq!(provider.metrics().put_requests, 0);

        // Reopen and prove binding is durably paused: neither ordinary
        // `publish_cycle` nor `resume_recovery` with original account can PUT!
        drop(db);
        let db = Db::init(dir.path()).unwrap();
        assert!(
            load_active_destination(&db).unwrap().is_none(),
            "missing rollback manifest MUST NOT prevent durably pausing binding on AccountChanged!"
        );
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(publish_cycle(
            &db,
            &stale_tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider
        )
        .is_err());
        let res_after = resume_recovery(
            &db,
            &paused_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(244_200),
        )
        .unwrap();
        assert_eq!(res_after.final_phase, RecoveryRunPhase::Cancelled);
        assert_eq!(provider.metrics().put_requests, 0);
    }

    // (f) (R5 Finding 3) Cancel at `AfterDbCommitBeforePublish` while active
    //     file hashing hits a permission/IO error (on Unix chmod 000 on
    //     `books/book-dune.epub`) -> revocation MUST STILL commit durably in
    //     SQLite (`is_active = 0`, `phase = 'cancelled'`) so reopening cannot
    //     publish via `publish_cycle` or `resume_recovery`!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut seen_run_id = String::new();
        let book_path = dir.path().join("books/book-dune.epub");
        let bp_clone = book_path.clone();
        let mut cancel_io_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                seen_run_id = rid.to_string();
                fs::set_permissions(&bp_clone, fs::Permissions::from_mode(0o000)).unwrap();
                cancel_clone.cancel();
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(245_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut cancel_io_hook),
            None,
        )
        .unwrap_err();
        // Restore permissions so TempDir cleanup succeeds cleanly.
        let _ = fs::set_permissions(&book_path, fs::Permissions::from_mode(0o644));
        assert!(matches!(err, RecoveryError::Cancelled { .. }));
        assert_eq!(provider.metrics().put_requests, 0);

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        assert!(
            load_active_destination(&db).unwrap().is_none(),
            "file hashing I/O error MUST NOT prevent durable revocation in SQLite!"
        );
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(publish_cycle(
            &db,
            &stale_tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider
        )
        .is_err());
        let res_after = resume_recovery(
            &db,
            &seen_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(245_100),
        )
        .unwrap();
        assert_eq!(res_after.final_phase, RecoveryRunPhase::Cancelled);
        assert_eq!(provider.metrics().put_requests, 0);
    }

    // (g) (R6 Finding 1) Inject a one-shot SQLite fault on revocation UPDATE
    //     at `AfterDbCommitBeforePublish` alongside `cancel.cancel()`:
    //     disk `Cancelled` marker MUST be written BEFORE the fallible SQLite
    //     revocation so after clearing the fault and reopening, `resume_recovery`
    //     retries the revocation, NEVER publishes, and ordinary `publish_cycle`
    //     is blocked!
    {
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let db_path = dir.path().join("quill.db");
        let mut seen_run_id = String::new();
        let mut fault_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                seen_run_id = rid.to_string();
                let conn2 = Connection::open(&db_path).unwrap();
                conn2
                    .execute_batch(
                        "CREATE TRIGGER abort_revoke_once
                         BEFORE UPDATE ON sync_destinations
                         WHEN NEW.is_active = 0
                         BEGIN
                           SELECT RAISE(ABORT, 'injected one-shot revocation fault');
                         END;",
                    )
                    .unwrap();
                cancel_clone.cancel();
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(246_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut fault_hook),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, RecoveryError::Db(_)),
            "SQLite revocation failure must propagate, got: {err:?}"
        );
        assert_eq!(provider.metrics().put_requests, 0);

        // Clear the one-shot fault and reopen!
        {
            let conn2 = Connection::open(&db_path).unwrap();
            conn2.execute_batch("DROP TRIGGER abort_revoke_once;").unwrap();
        }
        drop(db);
        let db = Db::init(dir.path()).unwrap();
        let res = resume_recovery(
            &db,
            &seen_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(246_100),
        )
        .unwrap();
        assert_eq!(
            res.final_phase,
            RecoveryRunPhase::Cancelled,
            "disk Cancelled marker must survive SQLite revocation failure and never publish!"
        );
        assert_eq!(provider.metrics().put_requests, 0);
        assert!(
            load_active_destination(&db).unwrap().is_none(),
            "resume must retry and complete SQLite binding revocation!"
        );
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(publish_cycle(
            &db,
            &stale_tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider
        )
        .is_err());
        assert_eq!(provider.metrics().put_requests, 0);
    }

    // (h) (R6 Finding 1) Signed-out restart with `provider = None` and
    //     `observed_account_id = None` on a paused `DbCommitted` run MUST pause
    //     the matching binding locally without requiring `Some(provider)`!
    {
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut pause_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                Err("pause before publish".to_string())
            } else {
                Ok(())
            }
        };
        let paused_run_id = match commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(247_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut pause_hook),
            None,
        )
        .unwrap_err()
        {
            RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
            other => panic!("unexpected: {other:?}"),
        };

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        let err = resume_recovery::<SimulatedProvider>(
            &db,
            &paused_run_id,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(247_100),
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::AccountChanged { .. }));
        assert!(
            load_active_destination(&db).unwrap().is_none(),
            "signed-out restart with provider=None must pause matching binding locally!"
        );
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(publish_cycle(
            &db,
            &stale_tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider
        )
        .is_err());
        assert_eq!(provider.metrics().put_requests, 0);
    }

    // (i) (R7 Finding 1) Journal-only I/O fault (read-only disposable run
    //     directory while `journal.json` stays readable and `quill.db` stays
    //     writable) during cancel at `AfterDbCommitBeforePublish` AND during
    //     signed-out `resume_recovery`: MUST STILL execute SQLite revocation
    //     (zero PUTs, inactive binding, and `Cancelled` on reopen after
    //     restoring permissions)!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // 1. Cancel at `AfterDbCommitBeforePublish` with read-only run dir
        let mut provider = SimulatedProvider::new();
        let (dir, db) = new_db();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let obs = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let mut seen_run_id = String::new();
        let data_dir_clone = dir.path().to_path_buf();
        let mut ro_cancel_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                seen_run_id = rid.to_string();
                let run_dir = data_dir_clone.join(format!(".sync-recovery/runs/{rid}"));
                fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o555)).unwrap();
                cancel_clone.cancel();
            }
            Ok(())
        };
        let err = commit_recovery_live(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(248_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&obs),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut ro_cancel_hook),
            None,
        )
        .unwrap_err();
        let run_dir = dir
            .path()
            .join(format!(".sync-recovery/runs/{seen_run_id}"));
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            matches!(err, RecoveryError::Io(_)),
            "journal write failure should surface after SQLite revocation, got: {err:?}"
        );
        assert_eq!(provider.metrics().put_requests, 0);

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        assert!(
            load_active_destination(&db).unwrap().is_none(),
            "journal-only I/O fault MUST NOT block SQLite binding revocation!"
        );
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: 1,
        };
        assert!(publish_cycle(
            &db,
            &stale_tok,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider
        )
        .is_err());
        let res = resume_recovery(
            &db,
            &seen_run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(248_100),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::Cancelled);
        assert_eq!(provider.metrics().put_requests, 0);

        // 2. Signed-out `resume_recovery` (`provider=None`, `observed=None`)
        //    with read-only run dir MUST still pause matching binding in SQLite!
        let mut provider2 = SimulatedProvider::new();
        let (dir2, db2) = new_db();
        let cancel2 = CancellationToken::new();
        let obs2 = SharedAccountObserver::new(Some("acct-1".to_string()));
        let prev2 = preview_recovery(&db2, &req, Some(&legacy_src), Some(&provider2)).unwrap();
        let mut pause2 = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforePublish {
                Err("pause before publish".to_string())
            } else {
                Ok(())
            }
        };
        let paused2 = match commit_recovery_live(
            &db2,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev2.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(249_000),
            },
            Some(&legacy_src),
            Some(&mut provider2),
            Some(&obs2),
            &cancel2,
            &DefaultSpaceProvider,
            Some(&mut pause2),
            None,
        )
        .unwrap_err()
        {
            RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
            other => panic!("unexpected: {other:?}"),
        };
        let run_dir2 = dir2.path().join(format!(".sync-recovery/runs/{paused2}"));
        fs::set_permissions(&run_dir2, fs::Permissions::from_mode(0o555)).unwrap();
        let err2 = resume_recovery::<SimulatedProvider>(
            &db2,
            &paused2,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(249_100),
        )
        .unwrap_err();
        fs::set_permissions(&run_dir2, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(err2, RecoveryError::Io(_)));

        drop(db2);
        let db2 = Db::init(dir2.path()).unwrap();
        assert!(
            load_active_destination(&db2).unwrap().is_none(),
            "read-only run dir on signed-out resume MUST NOT suppress SQLite pause!"
        );
        assert!(publish_cycle(
            &db2,
            &BindingToken {
                destination: dest,
                binding_epoch: 1,
            },
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider2,
        )
        .is_err());
        let res2 = resume_recovery(
            &db2,
            &paused2,
            Some(&mut provider2),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(249_200),
        )
        .unwrap();
        assert_eq!(res2.final_phase, RecoveryRunPhase::Cancelled);
        assert_eq!(provider2.metrics().put_requests, 0);
    }
}

#[test]
fn r3_finding_7_symlinked_active_books_and_final_boundary_file_drift() {
    let (legacy_src, _dune_bytes, _) = build_signature_legacy_source();
    let cancel = CancellationToken::new();
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // (a) Active `books/` symlink pointing at another directory MUST be refused
    //     with `InvalidActivePath` before ANY write or unlink!
    #[cfg(unix)]
    {
        let (dir, db) = new_db();
        let external_books = TempDir::new().unwrap();
        let _ = fs::remove_dir_all(dir.path().join("books"));
        std::os::unix::fs::symlink(external_books.path(), dir.path().join("books")).unwrap();
        let err = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None)
            .unwrap_err();
        assert!(matches!(err, RecoveryError::InvalidActivePath { .. }));
    }

    // (b) Removing an installed book file during `AfterFileInstallBeforeDbCommit`
    //     MUST fail closed with `StalePreview` (never commit missing bytes)!
    {
        let (dir, db) = new_db();
        let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        let mut del_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
                fs::remove_file(dir.path().join("books/book-dune.epub")).unwrap();
            }
            Ok(())
        };
        let err = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(250_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut del_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::StalePreview { .. }));
        let book_cnt: i64 = db
            .reader()
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(book_cnt, 0);
    }

    // (c) Replacing a book file slated for deletion (`book-deleted.epub`) during
    //     `AfterFileInstallBeforeDbCommit` MUST fail closed with `StalePreview`
    //     AND preserve the replacement bytes on disk!
    {
        let (dir, db) = new_db();
        write_device_json(dir.path(), "dev-mac-b");
        fs::write(
            dir.path().join("books/book-deleted.epub"),
            epub_bytes("old-deleted-copy"),
        )
        .unwrap();
        insert_book_row(
            &db,
            "book-deleted",
            "Temporary Draft",
            "Someone",
            "books/book-deleted.epub",
            "epub",
            "unread",
            0,
            None,
            1_500,
            1_500,
            "dev-mac-b",
            None,
            None,
        );
        let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        assert!(prev.suppressed_deleted_book_ids.contains(&"book-deleted".to_string()));

        let replacement_bytes = epub_bytes("brand-new-user-replacement");
        let rep_clone = replacement_bytes.clone();
        let mut rep_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
                fs::write(dir.path().join("books/book-deleted.epub"), &rep_clone).unwrap();
            }
            Ok(())
        };
        let err = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(251_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut rep_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::StalePreview { .. }));
        assert_eq!(
            fs::read(dir.path().join("books/book-deleted.epub")).unwrap(),
            replacement_bytes,
            "externally replaced file slated for deletion MUST be preserved!"
        );
    }

    // (d) Swapping `books/` aside to a symlink pointing at a temporary source
    //     `books/` containing identical `book-dune.epub` during
    //     `AfterFileInstallBeforeDbCommit` MUST be rejected AND error cleanup,
    //     `cancel_recovery_run`, and `resume_recovery` MUST NOT follow the
    //     symlink to delete the source original!
    #[cfg(unix)]
    {
        let (dir, db) = new_db();
        let external_src = TempDir::new().unwrap();
        let ext_books = external_src.path().join("books");
        fs::create_dir_all(&ext_books).unwrap();
        let orig_dune_copy = ext_books.join("book-dune.epub");
        fs::write(&orig_dune_copy, &_dune_bytes).unwrap();

        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        let mut seen_run_id = String::new();
        let ext_books_clone = ext_books.clone();
        let mut swap_hook = |b: RecoveryBoundary, rid: &str| {
            if b == RecoveryBoundary::AfterFileInstallBeforeDbCommit {
                seen_run_id = rid.to_string();
                fs::rename(dir.path().join("books"), dir.path().join("books-aside")).unwrap();
                std::os::unix::fs::symlink(&ext_books_clone, dir.path().join("books")).unwrap();
            }
            Ok(())
        };
        let err = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(252_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut swap_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::InvalidActivePath { .. }));
        assert!(
            orig_dune_copy.exists(),
            "error cleanup MUST NEVER follow symlinked books/ to delete source original!"
        );
        assert_eq!(fs::read(&orig_dune_copy).unwrap(), _dune_bytes);
        assert!(matches!(
            cancel_recovery_run(&db, &seen_run_id).unwrap_err(),
            RecoveryError::InvalidActivePath { .. }
        ));
        assert!(matches!(
            resume_recovery::<SimulatedProvider>(
                &db,
                &seen_run_id,
                None,
                PublicationRuntimeMode::OfflineSimulator,
                None,
                Some(252_100),
            )
            .unwrap_err(),
            RecoveryError::InvalidActivePath { .. }
        ));
        assert!(
            orig_dune_copy.exists(),
            "cancel/resume MUST NEVER follow symlinked books/ to delete source original!"
        );
    }

    // (e) Surviving second book row sharing the exact same `file_path` as a
    //     suppressed deleted book MUST NOT have its file unlinked post-commit!
    {
        let (dir, db) = new_db();
        write_device_json(dir.path(), "dev-mac-b");
        let shared_bytes = epub_bytes("shared-path-book");
        fs::write(dir.path().join("books/book-deleted.epub"), &shared_bytes).unwrap();
        insert_book_row(
            &db,
            "book-deleted",
            "Temporary Draft",
            "Someone",
            "books/book-deleted.epub",
            "epub",
            "unread",
            0,
            None,
            1_500,
            1_500,
            "dev-mac-b",
            None,
            None,
        );
        insert_book_row(
            &db,
            "book-surviving-alias",
            "Surviving Local Copy",
            "Local Auth",
            "books/book-deleted.epub",
            "epub",
            "reading",
            10,
            None,
            6_000,
            6_000,
            "dev-mac-b",
            None,
            None,
        );
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        assert!(prev.can_commit, "blockers={:?}", prev.blockers);
        assert!(prev
            .suppressed_deleted_book_ids
            .contains(&"book-deleted".to_string()));
        commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(253_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        assert!(
            dir.path().join("books/book-deleted.epub").exists(),
            "post-commit unlink MUST preserve file referenced by surviving book row!"
        );
        assert_eq!(
            fs::read(dir.path().join("books/book-deleted.epub")).unwrap(),
            shared_bytes
        );
    }
}

#[test]
fn r3_finding_8_corrupt_remote_blob_real_parsers_and_real_wal_frame_tamper() {
    let (legacy_src, dune_bytes, _dune_cover) = build_signature_legacy_source();
    let cancel = CancellationToken::new();

    // (a) `corrupt_stored_payload` on provider with UNCHANGED `head` metadata:
    //     joining device MUST fail closed in Phase 1 staging BEFORE committing
    //     rows, activating capture, or binding the destination!
    {
        let mut provider = SimulatedProvider::new();
        let dest = dest_key("acct-1", "lib-r3-f8-corrupt-blob");
        let (_da, db_a) = new_db();
        let req_a = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
        let com_a = commit_recovery(
            &db_a,
            &RecoveryConfirmation {
                request: req_a,
                expected_preview_fingerprint: prev_a.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(260_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_a,
            &com_a.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(260_100),
        )
        .unwrap();

        let blob_key =
            ObjectKey::blob(dest.library_id.clone(), Sha256Digest::from_bytes(&dune_bytes));
        assert!(provider.corrupt_stored_payload(&blob_key, b"corrupted-remote-bytes".to_vec()));

        let (_dj, db_j) = new_db();
        let req_j = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_j = preview_recovery(&db_j, &req_j, None, Some(&provider)).unwrap();
        let err_j = commit_recovery(
            &db_j,
            &RecoveryConfirmation {
                request: req_j,
                expected_preview_fingerprint: prev_j.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(260_200),
            },
            None,
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err_j, RecoveryError::StagingCopyFailed { .. }));
        assert_eq!(load_local_state(&db_j).unwrap().capture_state, CaptureState::Inactive);
        assert!(load_active_destination(&db_j).unwrap().is_none());
        let cnt: i64 = db_j
            .reader()
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 0);
    }

    // (b) Real parser rejections: ZIP with only `META-INF/container.xml`, fake
    //     PDF token string, and fake JPEG SOI+garbage+EOI ALL rejected!
    {
        let mut zip_buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zip_buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zw.start_file("META-INF/container.xml", opts).unwrap();
            std::io::Write::write_all(&mut zw, b"<container/>").unwrap();
            zw.finish().unwrap();
        }
        assert!(
            super::inventory::verify_readable_book_bytes(
                &zip_buf.into_inner(),
                crate::sync::merge::BookFormat::Epub
            )
            .is_err(),
            "ZIP with only container.xml must fail real EpubDoc parse"
        );
        assert!(
            super::inventory::verify_readable_book_bytes(
                b"%PDF-1.7\n1 0 obj endobj\n/Root\n%%EOF\n",
                crate::sync::merge::BookFormat::Pdf
            )
            .is_err(),
            "fake PDF token string must fail real PDF parse"
        );
        assert!(
            super::inventory::verify_readable_cover_bytes(
                b"\xFF\xD8\xFF\xE0not-a-real-jpeg-image\xFF\xD9"
            )
            .is_err(),
            "fake JPEG SOI/EOI without image must fail real JPEG decode"
        );
    }

    // (c) REAL SQLite WAL frame validation: produce a genuine WAL via rusqlite,
    //     then test (1) intact WAL passes, (2) single-bit payload flip inside a
    //     complete frame fails checksum, (3) frame salt corruption fails, and
    //     (4) real-header truncated frame fails!
    {
        let wal_dir = TempDir::new().unwrap();
        let raw_conn = Connection::open(wal_dir.path().join("quill.db")).unwrap();
        raw_conn
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        Db::run_migrations_on(&raw_conn).unwrap();
        raw_conn
            .execute(
                "INSERT INTO books
                 (id, title, author, description, cover_path, file_path, format, genre, pages,
                  status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
                 VALUES ('book-wal-real', 'Real WAL Book', 'Auth', NULL, NULL, 'books/book-wal-real.epub',
                         'epub', NULL, NULL, 'reading', 42, NULL, 100, 100, 'dev-w', NULL)",
                [],
            )
            .unwrap();
        let orig_db_bytes = fs::read(wal_dir.path().join("quill.db")).unwrap();
        let orig_wal_bytes = fs::read(wal_dir.path().join("quill.db-wal")).unwrap();
        assert!(orig_wal_bytes.len() > 32 + 24, "must have real WAL frames");
        drop(raw_conn);

        // 1. Intact real WAL succeeds and sees `book-wal-real`!
        let mut ok_src = SimulatedLegacySource::new("r3-f8-wal-ok");
        ok_src.insert_bytes("quill.db", orig_db_bytes.clone()).unwrap();
        ok_src.insert_bytes("quill.db-wal", orig_wal_bytes.clone()).unwrap();
        ok_src
            .insert_bytes("books/book-wal-real.epub", epub_bytes("wal-real"))
            .unwrap();
        let ok_inv = inventory_legacy_source(&ok_src).unwrap();
        assert!(ok_inv.unresolved.is_empty(), "unresolved={:?}", ok_inv.unresolved);
        assert!(ok_inv.library.books.contains_key("book-wal-real"));

        // 2. Single-bit payload flip inside a real complete WAL frame -> MUST fail!
        let mut flipped_wal = orig_wal_bytes.clone();
        flipped_wal[32 + 24 + 100] ^= 0x01;
        let mut flip_src = SimulatedLegacySource::new("r3-f8-wal-flip");
        flip_src.insert_bytes("quill.db", orig_db_bytes.clone()).unwrap();
        flip_src.insert_bytes("quill.db-wal", flipped_wal).unwrap();
        let flip_inv = inventory_legacy_source(&flip_src).unwrap();
        assert!(flip_inv.unresolved.iter().any(|u| matches!(
            u,
            UnresolvedItem::MalformedLegacyMetadata { kind, detail, .. }
                if kind == "legacy_db_wal" && detail.contains("checksum mismatch")
        )));

        // 3. Corrupted salt in real WAL frame 0 -> MUST fail!
        let mut salt_wal = orig_wal_bytes.clone();
        salt_wal[32 + 8] ^= 0xFF;
        let mut salt_src = SimulatedLegacySource::new("r3-f8-wal-salt");
        salt_src.insert_bytes("quill.db", orig_db_bytes.clone()).unwrap();
        salt_src.insert_bytes("quill.db-wal", salt_wal).unwrap();
        let salt_inv = inventory_legacy_source(&salt_src).unwrap();
        assert!(salt_inv.unresolved.iter().any(|u| matches!(
            u,
            UnresolvedItem::MalformedLegacyMetadata { kind, detail, .. }
                if kind == "legacy_db_wal" && detail.contains("salt")
        )));

        // 4. Truncated real WAL (valid header checksum + partial frame!) -> MUST fail!
        let trunc_wal = orig_wal_bytes[..orig_wal_bytes.len() - 17].to_vec();
        let mut trunc_src = SimulatedLegacySource::new("r3-f8-wal-trunc");
        trunc_src.insert_bytes("quill.db", orig_db_bytes).unwrap();
        trunc_src.insert_bytes("quill.db-wal", trunc_wal).unwrap();
        let trunc_inv = inventory_legacy_source(&trunc_src).unwrap();
        assert!(trunc_inv.unresolved.iter().any(|u| matches!(
            u,
            UnresolvedItem::MalformedLegacyMetadata { kind, detail, .. }
                if kind == "legacy_db_wal" && detail.contains("truncated")
        )));
    }
}

// =============================================================================
// Round 4 review regression tests (Findings 1, 2, 3, 5, 6, 8; Findings 4 & 7
// extended in `r3_finding_7` and `r3_finding_6` above)
// =============================================================================

#[test]
fn r4_finding_1_already_logged_pending_progress_preserves_80_and_stale_pending_delete_refused() {
    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-r4-f1");
    let cancel = CancellationToken::new();

    // Device A migrates `book-dune` at 80% (ts=5000).
    let (_dir_a, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(300_000),
        },
        Some(&legacy_src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(300_100),
    )
    .unwrap();

    // (a) Device B has stale 20% row AND still has the ALREADY-LOGGED
    //     `BookProgressSet(20, same CFI, ts=2000)` in `_pending_publish`
    //     (as left behind if retired `replay.rs` crashed after appending the log
    //     and before deleting `_pending_publish`).
    //     MUST preserve 80% with ZERO new reading_state versions!
    {
        let (dir_b, db_b) = new_db();
        write_device_json(dir_b.path(), "dev-mac-b");
        fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
        insert_book_row(
            &db_b,
            "book-dune",
            "Dune",
            "Frank Herbert",
            "books/book-dune.epub",
            "epub",
            "reading",
            20,
            Some("epubcfi(/6/4!/2)"),
            1_000,
            2_000,
            "dev-mac-b",
            Some("covers/book-dune.img"),
            Some(&dune_cover),
        );
        set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
        insert_pending_event(
            &db_b,
            "01HYZX0000000000000000EVB2",
            2_000,
            &LegacyEventBody::BookProgressSet {
                book: "book-dune".to_string(),
                progress: 20,
                cfi: Some("epubcfi(/6/4!/2)".to_string()),
            },
        );

        let req_b = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
        assert!(prev_b.can_commit, "blockers={:?}", prev_b.blockers);
        assert!(prev_b.conflicts.is_empty(), "conflicts={:?}", prev_b.conflicts);
        assert!(
            !prev_b
                .proven_local_edits
                .iter()
                .any(|e| e.domain == crate::sync::merge::SyncDomain::ReadingStates),
            "already-logged pending ProgressSet(20) must NOT be treated as unsent: {:?}",
            prev_b.proven_local_edits
        );

        let state_before_b = load_replica_state(&db_a).unwrap();
        let dune_rs_cands_before = state_before_b.reading_states["book-dune"]
            .position
            .candidates()
            .len();

        let com_b = commit_recovery(
            &db_b,
            &RecoveryConfirmation {
                request: req_b,
                expected_preview_fingerprint: prev_b.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(300_200),
            },
            None,
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_b,
            &com_b.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(300_300),
        )
        .unwrap();

        let state_b = load_replica_state(&db_b).unwrap();
        let proj_b = state_b.project();
        let pos = proj_b.reading_states["book-dune"].projected.as_ref().unwrap();
        assert_eq!(pos.progress, 80, "80% progress must be preserved!");
        assert_eq!(pos.locator.as_deref(), Some("epubcfi(/6/16!/4/2)"));
        assert_eq!(
            state_b.reading_states["book-dune"].position.candidates().len(),
            dune_rs_cands_before,
            "zero new reading_state versions may be minted for already-logged pending replay!"
        );
    }

    // (b) Unobserved stale pending `BookProgressSet(25, ts=2500)` (<= baseline
    //     5000) MUST be refused as `UnverifiableLegacyOperation` before any PUT!
    {
        let puts_before = provider.metrics().put_requests;
        let (dir_b2, db_b2) = new_db();
        write_device_json(dir_b2.path(), "dev-mac-b");
        fs::write(dir_b2.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
        insert_book_row(
            &db_b2,
            "book-dune",
            "Dune",
            "Frank Herbert",
            "books/book-dune.epub",
            "epub",
            "reading",
            25,
            Some("epubcfi(/6/5!/2)"),
            1_000,
            2_500,
            "dev-mac-b",
            Some("covers/book-dune.img"),
            Some(&dune_cover),
        );
        set_book_desc_genre(&db_b2, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
        insert_pending_event(
            &db_b2,
            "ob-stale-unlogged",
            2_500,
            &LegacyEventBody::BookProgressSet {
                book: "book-dune".to_string(),
                progress: 25,
                cfi: Some("epubcfi(/6/5!/2)".to_string()),
            },
        );
        let req = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db_b2, &req, None, Some(&provider)).unwrap();
        assert!(!prev.can_commit);
        assert!(prev.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                if entity_kind == "book" && entity_id == "book-dune"
        )));
        assert_eq!(provider.metrics().put_requests, puts_before);
    }

    // (c) Stale pending `BookDelete` (ts=2500 <= baseline max 5000) MUST be
    //     refused as `UnverifiableLegacyOperation` with ZERO PUTs!
    {
        let puts_before = provider.metrics().put_requests;
        let (dir_b3, db_b3) = new_db();
        write_device_json(dir_b3.path(), "dev-mac-b");
        insert_pending_event(
            &db_b3,
            "ob-stale-del",
            2_500,
            &LegacyEventBody::BookDelete {
                id: "book-dune".to_string(),
            },
        );
        let req = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db_b3, &req, None, Some(&provider)).unwrap();
        assert!(!prev.can_commit);
        assert!(prev.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                if entity_kind == "book" && entity_id == "book-dune"
        )));
        assert_eq!(provider.metrics().put_requests, puts_before);
    }

    // (d) (R5 Finding 1) Leave B at 20% with old CFI, then set `status = 'unread'`
    //     at ts=6000 with ONLY `BookStatusSet("unread")` pending! A status-only
    //     event MUST NOT prove the differing (20%, old CFI) progress/locator or
    //     overwrite A's 80%! Must refuse before publication with ZERO PUTs.
    {
        let puts_before = provider.metrics().put_requests;
        let (dir_b4, db_b4) = new_db();
        write_device_json(dir_b4.path(), "dev-mac-b");
        fs::write(dir_b4.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
        insert_book_row(
            &db_b4,
            "book-dune",
            "Dune",
            "Frank Herbert",
            "books/book-dune.epub",
            "epub",
            "unread",
            20,
            Some("epubcfi(/6/4!/2)"),
            1_000,
            6_000,
            "dev-mac-b",
            Some("covers/book-dune.img"),
            Some(&dune_cover),
        );
        set_book_desc_genre(&db_b4, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
        insert_pending_event(
            &db_b4,
            "ob-status-only",
            6_000,
            &LegacyEventBody::BookStatusSet {
                book: "book-dune".to_string(),
                status: "unread".to_string(),
            },
        );
        let req = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db_b4, &req, None, Some(&provider)).unwrap();
        assert!(
            !prev.can_commit,
            "status-only pending event with differing 20% progress/CFI MUST NOT auto-supersede 80%!"
        );
        assert!(prev.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                if entity_kind == "book" && entity_id == "book-dune"
        )));
        assert_eq!(provider.metrics().put_requests, puts_before);
    }
}

#[test]
fn r4_finding_2_v2_book_deletion_with_edited_local_book_and_stale_chat_with_new_offline_message() {
    let cancel = CancellationToken::new();

    // (a) Book ALIVE in baseline (`tombstone_ts == None`), then deleted in v2!
    //     Device B has post-M1 changed progress/title with NO outbox and NO
    //     children -> MUST NOT be silently deleted; surfaces decision conflict
    //     and `KeepLocalAsNewEdit` resurrects it in M2!
    {
        let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
        let mut provider = SimulatedProvider::new();
        let dest = dest_key("acct-1", "lib-r4-f2-v2-book-del");

        let (_dir_a, db_a) = new_db();
        let req_a = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
        let com_a = commit_recovery(
            &db_a,
            &RecoveryConfirmation {
                request: req_a,
                expected_preview_fingerprint: prev_a.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(310_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_a,
            &com_a.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(310_100),
        )
        .unwrap();

        // Now Device A deletes `book-dune` in M2/v2 (so baseline has NO book
        // tombstone, only v2 deleted lifecycle!).
        let active_a = load_active_destination(&db_a).unwrap().unwrap();
        crate::sync::capture::with_synced_tx(&db_a, |tx, ctx| {
            tx.execute("DELETE FROM highlights WHERE book_id = 'book-dune'", [])?;
            tx.execute("DELETE FROM books WHERE id = 'book-dune'", [])?;
            ctx.record_book_deleted(tx, "book-dune")?;
            Ok(())
        })
        .unwrap();
        let tok_a = BindingToken {
            destination: dest.clone(),
            binding_epoch: active_a.binding_epoch,
        };
        reconcile(
            &db_a,
            &tok_a,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some("acct-1".to_string()),
                now_ms: Some(310_200),
                ..Default::default()
            },
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        reconcile(
            &db_a,
            &tok_a,
            PublicationRuntimeMode::OfflineSimulator,
            &mut provider,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some("acct-1".to_string()),
                now_ms: Some(310_300),
                ..Default::default()
            },
        )
        .unwrap();

        // Device B has post-M1 edited progress & title on `book-dune`, ZERO
        // outbox entries, and ZERO children!
        let (dir_b, db_b) = new_db();
        write_device_json(dir_b.path(), "dev-mac-b");
        fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
        insert_book_row(
            &db_b,
            "book-dune",
            "Dune — Offline Edit",
            "Frank Herbert",
            "books/book-dune.epub",
            "epub",
            "reading",
            65,
            Some("epubcfi(/6/12!/2)"),
            1_000,
            9_000,
            "dev-mac-b",
            Some("covers/book-dune.img"),
            Some(&dune_cover),
        );
        set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));

        let req_b = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
        assert!(
            !prev_b
                .suppressed_deleted_book_ids
                .contains(&"book-dune".to_string()),
            "v2-deleted book with post-M1 local edit MUST NOT be silently suppressed!"
        );
        assert!(prev_b.conflicts.iter().any(|c| {
            c.conflict_id == "book:book-dune:deleted_vs_local_edit"
                && c.kind == ConflictKind::DeletedInBaselineWithLocalEdit
                && c.allowed_choices
                    .contains(&ConflictDecisionChoice::KeepLocalAsNewEdit)
        }));

        // (c) (R5 Finding 2) BEFORE resurrecting on provider: test B with the
        //     EXACT baseline row & timestamp (so `has_unpublished_edit == false`)
        //     but a DIFFERENT valid EPUB under `books/book-dune.epub`!
        //     Anchor check MUST run BEFORE suppression -> `AnchorMismatch`,
        //     `can_commit == false`, rows & incompatible bytes intact, ZERO PUTs!
        {
            let puts_before = provider.metrics().put_requests;
            let (dir_b_alt, db_b_alt) = new_db();
            write_device_json(dir_b_alt.path(), "dev-mac-b");
            let incompatible_epub = epub_bytes("completely-different-book-under-same-id");
            fs::write(dir_b_alt.path().join("books/book-dune.epub"), &incompatible_epub).unwrap();
            insert_book_row(
                &db_b_alt,
                "book-dune",
                "Dune",
                "Frank Herbert",
                "books/book-dune.epub",
                "epub",
                "reading",
                80,
                Some("epubcfi(/6/16!/4/2)"),
                1_000,
                5_000,
                "dev-mac-a",
                Some("covers/book-dune.img"),
                Some(&dune_cover),
            );
            set_book_desc_genre(&db_b_alt, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
            let prev_alt = preview_recovery(&db_b_alt, &req_b, None, Some(&provider)).unwrap();
            assert!(!prev_alt.can_commit);
            assert!(
                !prev_alt
                    .suppressed_deleted_book_ids
                    .contains(&"book-dune".to_string()),
                "incompatible EPUB under v2-deleted book ID MUST NOT be suppressed!"
            );
            assert!(prev_alt
                .conflicts
                .iter()
                .any(|c| c.kind == ConflictKind::AnchorMismatch && c.entity_id == "book-dune"));
            assert_eq!(
                fs::read(dir_b_alt.path().join("books/book-dune.epub")).unwrap(),
                incompatible_epub
            );
            assert_eq!(provider.metrics().put_requests, puts_before);
        }

        // (d) (R5 Finding 2) Exact baseline row & matching EPUB, PLUS a pending
        //     `CollectionBookAdd` referencing the v2-deleted `book-dune`!
        //     MUST refuse with `UnverifiableLegacyOperation` BEFORE suppression,
        //     leaving rows & bytes intact with ZERO PUTs!
        {
            let puts_before = provider.metrics().put_requests;
            let (dir_b_mem, db_b_mem) = new_db();
            write_device_json(dir_b_mem.path(), "dev-mac-b");
            fs::write(dir_b_mem.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
            insert_book_row(
                &db_b_mem,
                "book-dune",
                "Dune",
                "Frank Herbert",
                "books/book-dune.epub",
                "epub",
                "reading",
                80,
                Some("epubcfi(/6/16!/4/2)"),
                1_000,
                5_000,
                "dev-mac-a",
                Some("covers/book-dune.img"),
                Some(&dune_cover),
            );
            set_book_desc_genre(&db_b_mem, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
            db_b_mem
                .with_tx(|tx| {
                    tx.execute(
                        "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
                         VALUES ('col-local', 'Local Shelf', 1, 9000, 9000, 'dev-mac-b')",
                        [],
                    )?;
                    tx.execute(
                        "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
                         VALUES ('col-local', 'book-dune', 9000, 9000, 'dev-mac-b')",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();
            insert_pending_event(
                &db_b_mem,
                "ob-mem-on-deleted-book",
                9_000,
                &LegacyEventBody::CollectionBookAdd {
                    collection: "col-local".to_string(),
                    book: "book-dune".to_string(),
                },
            );
            let prev_mem = preview_recovery(&db_b_mem, &req_b, None, Some(&provider)).unwrap();
            assert!(!prev_mem.can_commit);
            assert!(
                !prev_mem
                    .suppressed_deleted_book_ids
                    .contains(&"book-dune".to_string()),
                "deleted book with pending CollectionBookAdd MUST NOT be suppressed!"
            );
            assert!(prev_mem.blockers.iter().any(|b| matches!(
                b,
                RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                    if entity_kind == "collection_book" && entity_id == "col-local:book-dune"
            )));
            assert_eq!(fs::read(dir_b_mem.path().join("books/book-dune.epub")).unwrap(), dune_bytes);
            assert_eq!(provider.metrics().put_requests, puts_before);
        }

        // (e) (R6 Finding 3) Real post-M1 case with capture inactive and NO
        //     `_pending_publish` entry: local `collection_books` row linking
        //     `('col-local', 'book-dune')` at ts=9000 -> MUST NOT be suppressed
        //     or silently deleted; refuses with `UnverifiableLegacyOperation`,
        //     keeping the link, book row, and bytes intact with ZERO PUTs!
        {
            let puts_before = provider.metrics().put_requests;
            let (dir_b_post_m1, db_b_post_m1) = new_db();
            write_device_json(dir_b_post_m1.path(), "dev-mac-b");
            fs::write(dir_b_post_m1.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
            insert_book_row(
                &db_b_post_m1,
                "book-dune",
                "Dune",
                "Frank Herbert",
                "books/book-dune.epub",
                "epub",
                "reading",
                80,
                Some("epubcfi(/6/16!/4/2)"),
                1_000,
                5_000,
                "dev-mac-a",
                Some("covers/book-dune.img"),
                Some(&dune_cover),
            );
            set_book_desc_genre(&db_b_post_m1, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
            db_b_post_m1
                .with_tx(|tx| {
                    tx.execute(
                        "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
                         VALUES ('col-local', 'Local Shelf', 1, 9000, 9000, 'dev-mac-b')",
                        [],
                    )?;
                    tx.execute(
                        "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
                         VALUES ('col-local', 'book-dune', 9000, 9000, 'dev-mac-b')",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();

            let prev_pm1 =
                preview_recovery(&db_b_post_m1, &req_b, None, Some(&provider)).unwrap();
            assert!(!prev_pm1.can_commit);
            assert!(
                !prev_pm1
                    .suppressed_deleted_book_ids
                    .contains(&"book-dune".to_string()),
                "deleted book with post-M1 collection_books link (no outbox) MUST NOT be suppressed!"
            );
            assert!(prev_pm1.blockers.iter().any(|b| matches!(
                b,
                RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                    if entity_kind == "collection_book" && entity_id == "col-local:book-dune"
            )));
            let link_cnt: i64 = db_b_post_m1
                .reader()
                .query_row(
                    "SELECT COUNT(*) FROM collection_books WHERE collection_id = 'col-local' AND book_id = 'book-dune'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(link_cnt, 1, "post-M1 membership link must survive!");
            assert_eq!(
                fs::read(dir_b_post_m1.path().join("books/book-dune.epub")).unwrap(),
                dune_bytes
            );
            assert_eq!(provider.metrics().put_requests, puts_before);
        }

        let mut decisions = BTreeMap::new();
        decisions.insert(
            "book:book-dune:deleted_vs_local_edit".to_string(),
            ConflictDecisionChoice::KeepLocalAsNewEdit,
        );
        let com_b = commit_recovery(
            &db_b,
            &RecoveryConfirmation {
                request: req_b,
                expected_preview_fingerprint: prev_b.preview_fingerprint,
                decisions,
                publish_approved: true,
                now_ms: Some(310_400),
            },
            None,
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_b,
            &com_b.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(310_500),
        )
        .unwrap();

        let proj_b = load_replica_state(&db_b).unwrap().project();
        assert_eq!(
            proj_b.books.get("book-dune").and_then(|b| b.title.as_deref()),
            Some("Dune — Offline Edit"),
            "KeepLocalAsNewEdit must resurrect v2-deleted book with B's title!"
        );
        assert_eq!(
            proj_b.reading_states["book-dune"]
                .projected
                .as_ref()
                .map(|p| p.progress),
            Some(65)
        );
    }

    // (b) Stale tombstoned chat on Device B WITH a brand-new offline message
    //     (`msg-offline`, never observed in baseline) MUST NOT be silently
    //     pruned — emits `UnverifiableLegacyOperation` with ZERO PUTs!
    {
        let mut src = SimulatedLegacySource::new("r4-f2-chat");
        let b_bytes = epub_bytes("r4-f2-chat-book");
        let cov = png_bytes("r4-f2-chat-cov");
        src.insert_bytes("books/book-1.epub", b_bytes.clone()).unwrap();
        src.insert_bytes("covers/book-1.img", cov.clone()).unwrap();

        let mut snap = LegacySnapshotState::default();
        snap.books.insert(
            "book-1".to_string(),
            LegacyBookRow {
                title: "Chat Book".to_string(),
                author: "Auth".to_string(),
                description: None,
                cover_path: Some("covers/book-1.img".to_string()),
                file_path: "books/book-1.epub".to_string(),
                format: "epub".to_string(),
                genre: None,
                pages: None,
                status: "reading".to_string(),
                progress: 10,
                current_cfi: None,
                created_at: 1_000,
                updated_at: 1_000,
                updated_by_device: "dev-a".to_string(),
                cover_data: None,
            },
        );
        snap.tombstones.insert(
            "chat".to_string(),
            vec![LegacyTombstoneRow {
                id: "chat-tomb".to_string(),
                ts: 4_000,
            }],
        );
        src.insert_snapshot(
            "dev-a",
            &LegacySnapshot {
                v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
                device: "dev-a".to_string(),
                id: "01R4F20000000000000000SNPA".to_string(),
                generated_at: 5_000,
                truncated_before: None,
                state: snap,
            },
        )
        .unwrap();
        src.insert_log_events(
            "dev-b",
            &[make_event(
                "01R4F20000000000000000EVB1",
                2_000,
                "dev-b",
                LegacyEventBody::ChatCreate {
                    id: "chat-tomb".to_string(),
                    book: "book-1".to_string(),
                    title: "Old Chat".to_string(),
                    model: None,
                },
            )],
        )
        .unwrap();

        let mut provider = SimulatedProvider::new();
        let dest = dest_key("acct-1", "lib-r4-f2-chat");
        let (_dir_a, db_a) = new_db();
        let req_a = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a = preview_recovery(&db_a, &req_a, Some(&src), Some(&provider)).unwrap();
        let com_a = commit_recovery(
            &db_a,
            &RecoveryConfirmation {
                request: req_a,
                expected_preview_fingerprint: prev_a.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(311_000),
            },
            Some(&src),
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_a,
            &com_a.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-1"),
            Some(311_100),
        )
        .unwrap();

        let puts_before = provider.metrics().put_requests;
        let (dir_b, db_b) = new_db();
        write_device_json(dir_b.path(), "dev-b");
        fs::write(dir_b.path().join("books/book-1.epub"), &b_bytes).unwrap();
        insert_book_row(
            &db_b,
            "book-1",
            "Chat Book",
            "Auth",
            "books/book-1.epub",
            "epub",
            "reading",
            10,
            None,
            1_000,
            1_000,
            "dev-a",
            Some("covers/book-1.img"),
            Some(&cov),
        );
        db_b.with_tx(|tx| {
            tx.execute(
                "INSERT INTO chats (id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device)
                 VALUES ('chat-tomb', 'book-1', 'Old Chat', NULL, 0, NULL, 2000, 2000, 'dev-b')",
                [],
            )?;
            tx.execute(
                "INSERT INTO chat_messages (id, chat_id, role, content, context, metadata, created_at, updated_at)
                 VALUES ('msg-offline-new', 'chat-tomb', 'user', 'Important offline question', NULL, NULL, 6000, 6000)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let req_b = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
        assert!(!prev_b.can_commit);
        assert!(prev_b.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                if (entity_kind == "chat" && entity_id == "chat-tomb")
                    || (entity_kind == "chat_message" && entity_id == "msg-offline-new")
        )));
        assert_eq!(provider.metrics().put_requests, puts_before);
    }
}

#[test]
fn r4_finding_3_collection_delete_vs_new_v2_membership_and_pending_membership_add_vs_v2_removal() {
    let cancel = CancellationToken::new();
    let mut src = SimulatedLegacySource::new("r4-f3");
    let b1_bytes = epub_bytes("r4-f3-b1");
    let b2_bytes = epub_bytes("r4-f3-b2");
    let cov = png_bytes("r4-f3-cov");
    src.insert_bytes("books/b1.epub", b1_bytes.clone()).unwrap();
    src.insert_bytes("books/b2.epub", b2_bytes.clone()).unwrap();
    src.insert_bytes("covers/b1.img", cov.clone()).unwrap();

    let mut snap = LegacySnapshotState::default();
    for (bid, title, path) in [
        ("b1", "Book One", "books/b1.epub"),
        ("b2", "Book Two", "books/b2.epub"),
    ] {
        snap.books.insert(
            bid.to_string(),
            LegacyBookRow {
                title: title.to_string(),
                author: "Auth".to_string(),
                description: None,
                cover_path: Some("covers/b1.img".to_string()),
                file_path: path.to_string(),
                format: "epub".to_string(),
                genre: None,
                pages: None,
                status: "reading".to_string(),
                progress: 10,
                current_cfi: None,
                created_at: 1_000,
                updated_at: 1_000,
                updated_by_device: "dev-a".to_string(),
                cover_data: None,
            },
        );
    }
    snap.collections.insert(
        "col-1".to_string(),
        LegacyCollectionRow {
            name: "Shelf".to_string(),
            sort_order: 1,
            created_at: 1_000,
            updated_at: 1_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    snap.collection_books.insert(
        "col-1:b1".to_string(),
        LegacyCollectionBookRow {
            collection_id: "col-1".to_string(),
            book_id: "b1".to_string(),
            created_at: 1_000,
            updated_at: 1_000,
            updated_by_device: "dev-a".to_string(),
        },
    );
    src.insert_snapshot(
        "dev-a",
        &LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            device: "dev-a".to_string(),
            id: "01R4F30000000000000000SNPA".to_string(),
            generated_at: 5_000,
            truncated_before: None,
            state: snap,
        },
    )
    .unwrap();

    let mut provider = SimulatedProvider::new();
    let dest = dest_key("acct-1", "lib-r4-f3");
    let (_dir_a, db_a) = new_db();
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&src), Some(&provider)).unwrap();
    let com_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a,
            expected_preview_fingerprint: prev_a.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(320_000),
        },
        Some(&src),
        Some(&mut provider),
        &cancel,
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    resume_recovery(
        &db_a,
        &com_a.run_id,
        Some(&mut provider),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-1"),
        Some(320_100),
    )
    .unwrap();

    // Device A (in v2) adds membership `(col-1, b2)` AND removes `(col-1, b1)`
    // WITHOUT modifying `col-1`'s own fields!
    let active_a = load_active_destination(&db_a).unwrap().unwrap();
    crate::sync::capture::with_synced_tx(&db_a, |tx, ctx| {
        tx.execute(
            "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
             VALUES ('col-1', 'b2', 320200, 320200, 'migration')",
            [],
        )?;
        ctx.record_membership_added(tx, "col-1", "b2")?;
        tx.execute(
            "DELETE FROM collection_books WHERE collection_id = 'col-1' AND book_id = 'b1'",
            [],
        )?;
        ctx.record_membership_removed(tx, "col-1", "b1")?;
        Ok(())
    })
    .unwrap();
    let tok_a = BindingToken {
        destination: dest.clone(),
        binding_epoch: active_a.binding_epoch,
    };
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(320_250),
            ..Default::default()
        },
    )
    .unwrap();
    provider.confirm_all_staged().unwrap();
    reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::OfflineSimulator,
        &mut provider,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-1".to_string()),
            now_ms: Some(320_300),
            ..Default::default()
        },
    )
    .unwrap();

    let puts_before = provider.metrics().put_requests;
    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest),
        observed_account_id: Some("acct-1".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // (a) Pending `CollectionDelete` on `col-1` MUST be refused because of
    //     newer v2 membership `(col-1, b2)`, with ZERO PUTs!
    {
        let (dir_b1, db_b1) = new_db();
        write_device_json(dir_b1.path(), "dev-b");
        fs::write(dir_b1.path().join("books/b1.epub"), &b1_bytes).unwrap();
        fs::write(dir_b1.path().join("books/b2.epub"), &b2_bytes).unwrap();
        insert_book_row(
            &db_b1, "b1", "Book One", "Auth", "books/b1.epub", "epub", "reading", 10, None,
            1_000, 1_000, "dev-a", Some("covers/b1.img"), Some(&cov),
        );
        insert_book_row(
            &db_b1, "b2", "Book Two", "Auth", "books/b2.epub", "epub", "reading", 10, None,
            1_000, 1_000, "dev-a", Some("covers/b1.img"), Some(&cov),
        );
        insert_pending_event(
            &db_b1,
            "ob-col-del",
            9_000,
            &LegacyEventBody::CollectionDelete {
                id: "col-1".to_string(),
            },
        );
        let prev = preview_recovery(&db_b1, &req_b, None, Some(&provider)).unwrap();
        assert!(!prev.can_commit);
        assert!(prev.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                if entity_kind == "collection" && entity_id == "col-1"
        )));
        assert_eq!(provider.metrics().put_requests, puts_before);
    }

    // (b) Pending `CollectionBookAdd(col-1, b1)` MUST be refused because a v2
    //     writer removed `(col-1, b1)`, with ZERO PUTs!
    {
        let (dir_b2, db_b2) = new_db();
        write_device_json(dir_b2.path(), "dev-b");
        fs::write(dir_b2.path().join("books/b1.epub"), &b1_bytes).unwrap();
        fs::write(dir_b2.path().join("books/b2.epub"), &b2_bytes).unwrap();
        insert_book_row(
            &db_b2, "b1", "Book One", "Auth", "books/b1.epub", "epub", "reading", 10, None,
            1_000, 1_000, "dev-a", Some("covers/b1.img"), Some(&cov),
        );
        insert_book_row(
            &db_b2, "b2", "Book Two", "Auth", "books/b2.epub", "epub", "reading", 10, None,
            1_000, 1_000, "dev-a", Some("covers/b1.img"), Some(&cov),
        );
        db_b2
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
                     VALUES ('col-1', 'Shelf', 1, 1000, 1000, 'dev-a')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
                     VALUES ('col-1', 'b1', 9000, 9000, 'dev-b')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        insert_pending_event(
            &db_b2,
            "ob-mem-add",
            9_000,
            &LegacyEventBody::CollectionBookAdd {
                collection: "col-1".to_string(),
                book: "b1".to_string(),
            },
        );
        let prev = preview_recovery(&db_b2, &req_b, None, Some(&provider)).unwrap();
        assert!(!prev.can_commit);
        assert!(prev.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::UnverifiableLegacyOperation { entity_kind, entity_id, .. }
                if entity_kind == "collection_book" && entity_id == "col-1:b1"
        )));
        assert_eq!(provider.metrics().put_requests, puts_before);
    }
}

#[test]
fn r4_finding_5_second_connection_settings_edit_at_after_rollback_and_after_publish() {
    let (legacy_src, dune_bytes, _) = build_signature_legacy_source();
    let cancel = CancellationToken::new();

    // (a) Second SQLite connection modifies `settings` during
    //     `AfterRollbackVerified` and returns `Ok(())` -> commit MUST fail
    //     closed with `StalePreview`, preserving the settings edit!
    {
        let (dir, db) = new_db();
        let req = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        let db_path = dir.path().join("quill.db");
        let mut settings_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterRollbackVerified {
                let conn2 = Connection::open(&db_path).unwrap();
                conn2
                    .execute(
                        "INSERT OR REPLACE INTO settings (key, value) VALUES ('theme', 'sepia-r4')",
                        [],
                    )
                    .unwrap();
            }
            Ok(())
        };
        let err = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(330_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut settings_hook),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::StalePreview { .. }));
        let theme: String = db
            .reader()
            .query_row("SELECT value FROM settings WHERE key = 'theme'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(theme, "sepia-r4");
        assert!(!dir.path().join("books/book-dune.epub").exists());
    }

    // (b) Second SQLite connection modifies `settings` during
    //     `AfterPublishBeforeFinalize` and returns `Ok(())` -> commit finishes
    //     WITHOUT absorbing the edit into rollback guards, so immediate
    //     `rollback_recovery_run` MUST reject with `RollbackRejectedStale`,
    //     preserving the settings edit, book bytes, AND verified backup!
    {
        let mut provider = SimulatedProvider::new();
        let dest = dest_key("acct-1", "lib-r4-f5-after-pub");
        let (dir, db) = new_db();
        let req = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest),
            observed_account_id: Some("acct-1".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&provider)).unwrap();
        let db_path = dir.path().join("quill.db");
        let mut settings_hook = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterPublishBeforeFinalize {
                let conn2 = Connection::open(&db_path).unwrap();
                conn2
                    .execute(
                        "INSERT OR REPLACE INTO settings (key, value) VALUES ('theme', 'midnight-r4')",
                        [],
                    )
                    .unwrap();
            }
            Ok(())
        };
        let report = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(331_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut settings_hook),
            None,
        )
        .unwrap();

        let rb_err = rollback_recovery_run(&db, &report.run_id).unwrap_err();
        assert!(
            matches!(rb_err, RecoveryError::RollbackRejectedStale { .. }),
            "rollback MUST refuse after settings edit in AfterPublishBeforeFinalize, got: {rb_err:?}"
        );
        let theme: String = db
            .reader()
            .query_row("SELECT value FROM settings WHERE key = 'theme'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(theme, "midnight-r4", "settings edit MUST survive!");
        assert_eq!(
            fs::read(dir.path().join("books/book-dune.epub")).unwrap(),
            dune_bytes,
            "committed book bytes MUST survive!"
        );
        let rb_dir = dir.path().join(&report.rollback_rel_dir);
        assert!(rb_dir.join("manifest.json").exists(), "verified backup MUST remain intact!");
        assert!(rb_dir.join("quill.db").exists());
    }
}

#[test]
fn r4_finding_6_standalone_writer_before_db_restore_and_non_clobbering_interrupted_rollback_resume()
{
    let (legacy_src, dune_bytes, _) = build_signature_legacy_source();
    let cancel = CancellationToken::new();
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // (a) Standalone SQLite writer commits inside `RollbackBoundary::BeforeDbRestore`
    //     and returns `Ok(())` -> MUST be caught inside `BEGIN IMMEDIATE`,
    //     refused as `RollbackRejectedStale`, preserving the standalone row AND
    //     verified backup, and NOT leaving the journal stuck in `RollingBack`!
    {
        let (dir, db) = new_db();
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        let report = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req.clone(),
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(340_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();

        let db_path = dir.path().join("quill.db");
        let mut writer_hook = |b: RollbackBoundary, _rid: &str| {
            if b == RollbackBoundary::BeforeDbRestore {
                let conn2 = Connection::open(&db_path).unwrap();
                conn2
                    .execute(
                        "INSERT OR REPLACE INTO settings (key, value) VALUES ('mcp_note', 'standalone-writer-wins')",
                        [],
                    )
                    .unwrap();
            }
            Ok(())
        };
        let err = rollback_recovery_run_with_hook(&db, &report.run_id, Some(&mut writer_hook))
            .unwrap_err();
        assert!(
            matches!(err, RecoveryError::RollbackRejectedStale { .. }),
            "standalone writer commit at BeforeDbRestore must be rejected, got: {err:?}"
        );
        let note: String = db
            .reader()
            .query_row("SELECT value FROM settings WHERE key = 'mcp_note'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(note, "standalone-writer-wins");
        assert!(dir.path().join(&report.rollback_rel_dir).join("quill.db").exists());
        assert!(
            detect_local_evidence(&db)
                .unwrap()
                .incomplete_recovery_run_ids
                .is_empty(),
            "rejected rollback before DB restore must not leave run stuck in RollingBack"
        );
    }

    // (b) Commit unlinks suppressed deleted book (`book-deleted.epub`,
    //     persisted in `planned_deleted_book_paths` before commit/unlink) while
    //     leaving untouched pre-existing `pre-local.epub` intact.
    //     Interrupt rollback at `AfterDbRestoreBeforeFileRestore`, THEN:
    //       1. Modify `pre-local.epub` on disk (user replacement), AND
    //       2. Insert a new `settings` row into the already-restored live DB!
    //     Resuming rollback MUST succeed cleanly (`RolledBack`), restore missing
    //     `book-deleted.epub`, remove newly installed `book-dune.epub`, preserve
    //     the replaced `pre-local.epub` bytes WITHOUT clobbering them, AND
    //     preserve the later DB `settings` edit!
    {
        let (dir, db) = new_db();
        write_device_json(dir.path(), "dev-mac-b");
        let pre_local_orig = epub_bytes("pre-local-orig");
        let deleted_orig = epub_bytes("deleted-orig-needed-on-rb");
        fs::write(dir.path().join("books/pre-local.epub"), &pre_local_orig).unwrap();
        fs::write(dir.path().join("books/book-deleted.epub"), &deleted_orig).unwrap();
        insert_book_row(
            &db,
            "pre-local",
            "Pre Local",
            "Local Auth",
            "books/pre-local.epub",
            "epub",
            "reading",
            15,
            None,
            5_500,
            5_500,
            "dev-mac-b",
            None,
            None,
        );
        insert_book_row(
            &db,
            "book-deleted",
            "Temporary Draft",
            "Someone",
            "books/book-deleted.epub",
            "epub",
            "unread",
            0,
            None,
            1_500,
            1_500,
            "dev-mac-b",
            None,
            None,
        );

        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        assert!(prev
            .suppressed_deleted_book_ids
            .contains(&"book-deleted".to_string()));
        let report = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(341_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        assert!(!dir.path().join("books/book-deleted.epub").exists());
        assert_eq!(fs::read(dir.path().join("books/book-dune.epub")).unwrap(), dune_bytes);

        let mut crash_after_db = |b: RollbackBoundary, _rid: &str| {
            if b == RollbackBoundary::AfterDbRestoreBeforeFileRestore {
                Err("crash after DB restore before file repair".to_string())
            } else {
                Ok(())
            }
        };
        let err = rollback_recovery_run_with_hook(&db, &report.run_id, Some(&mut crash_after_db))
            .unwrap_err();
        assert!(matches!(
            err,
            RecoveryError::RollbackInterruptedAtBoundary {
                boundary: RollbackBoundary::AfterDbRestoreBeforeFileRestore,
                ..
            }
        ));

        // While paused in `RollingBack` after DB restore:
        // 1) Replace untouched `pre-local.epub` with user's new bytes
        let user_replacement = epub_bytes("user-replaced-pre-local-bytes");
        fs::write(dir.path().join("books/pre-local.epub"), &user_replacement).unwrap();
        // 2) Write a new `settings` row into the already-restored live DB!
        db.with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('post_restore_edit', 'kept')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        let res = resume_recovery::<SimulatedProvider>(
            &db,
            &report.run_id,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(341_100),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::RolledBack);
        assert!(res.restored_from_rollback);

        // Missing file needed by restored row MUST be restored!
        assert_eq!(
            fs::read(dir.path().join("books/book-deleted.epub")).unwrap(),
            deleted_orig,
            "missing deleted book file must be restored from verified backup!"
        );
        // Newly installed run-owned file MUST be removed!
        assert!(!dir.path().join("books/book-dune.epub").exists());
        // User's replacement bytes for untouched `pre-local.epub` MUST survive!
        assert_eq!(
            fs::read(dir.path().join("books/pre-local.epub")).unwrap(),
            user_replacement,
            "file repair MUST NOT clobber user replacement bytes!"
        );
        // Later DB edit after DB restore MUST survive!
        let kept: String = db
            .reader()
            .query_row(
                "SELECT value FROM settings WHERE key = 'post_restore_edit'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, "kept");
    }

    // (c) (R5 Finding 5) Modify a setting inside the BACKUP DB (`rollback/quill.db`)
    //     during `RollbackBoundary::BeforeDbRestore` (and also test adding an
    //     unverified `rollback/quill.db-wal` overlay) -> MUST fail with
    //     `RollbackVerificationFailed`, leave live DB unchanged, and NOT leave
    //     `detect_local_evidence` stuck in `RollingBack`!
    {
        let (dir, db) = new_db();
        let req_c = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req_c, Some(&legacy_src), None).unwrap();
        let report = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_c,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(342_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();

        let backup_db_path = dir.path().join(&report.rollback_rel_dir).join("quill.db");
        let backup_db_clone = backup_db_path.clone();
        let live_fp_before = db_fingerprint_now(&db);
        let mut tamper_backup_hook = |b: RollbackBoundary, _rid: &str| {
            if b == RollbackBoundary::BeforeDbRestore {
                let bconn = Connection::open(&backup_db_clone).unwrap();
                bconn
                    .execute(
                        "INSERT OR REPLACE INTO settings (key, value) VALUES ('tampered', 'evil')",
                        [],
                    )
                    .unwrap();
            }
            Ok(())
        };
        let err = rollback_recovery_run_with_hook(&db, &report.run_id, Some(&mut tamper_backup_hook))
            .unwrap_err();
        assert!(
            matches!(err, RecoveryError::RollbackVerificationFailed { .. }),
            "tampered backup DB at BeforeDbRestore must fail verification, got: {err:?}"
        );
        assert_eq!(db_fingerprint_now(&db), live_fp_before, "live DB must stay unchanged!");
        assert!(
            detect_local_evidence(&db)
                .unwrap()
                .incomplete_recovery_run_ids
                .is_empty(),
            "failed backup re-verification must not leave journal stuck in RollingBack!"
        );
        // Also verify unverified WAL sidecar overlay in backup dir is rejected!
        let (dir_w, db_w) = new_db();
        let req_w = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_w =
            preview_recovery::<SimulatedProvider>(&db_w, &req_w, Some(&legacy_src), None).unwrap();
        let rep_w = commit_recovery::<SimulatedProvider>(
            &db_w,
            &RecoveryConfirmation {
                request: req_w,
                expected_preview_fingerprint: prev_w.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(342_500),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        let wal_overlay = dir_w.path().join(&rep_w.rollback_rel_dir).join("quill.db-wal");
        let wal_clone = wal_overlay.clone();
        let mut wal_hook = |b: RollbackBoundary, _rid: &str| {
            if b == RollbackBoundary::BeforeDbRestore {
                fs::write(&wal_clone, b"fake-wal-overlay").unwrap();
            }
            Ok(())
        };
        let wal_err = rollback_recovery_run_with_hook(&db_w, &rep_w.run_id, Some(&mut wal_hook))
            .unwrap_err();
        assert!(matches!(wal_err, RecoveryError::RollbackVerificationFailed { .. }));
    }

    // (d) (R5 Finding 6a) Local-only crash right after SQLite commit (before
    //     journal update): `post_commit_files_fingerprint` was ALREADY persisted
    //     inside `BEGIN IMMEDIATE`, so after reopen + `resume_recovery` ->
    //     `Completed`, explicit rollback of the unchanged run MUST succeed!
    {
        let (dir, db) = new_db();
        let req_d = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req_d, Some(&legacy_src), None).unwrap();
        let mut crash_after_commit = |b: RecoveryBoundary, _rid: &str| {
            if b == RecoveryBoundary::AfterDbCommitBeforeJournalUpdate {
                Err("crash right after commit".to_string())
            } else {
                Ok(())
            }
        };
        let run_id = match commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_d,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(343_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            Some(&mut crash_after_commit),
            None,
        )
        .unwrap_err()
        {
            RecoveryError::InterruptedAtBoundary { run_id, .. } => run_id,
            other => panic!("unexpected: {other:?}"),
        };

        // Verify `post_commit_files_fingerprint` is ALREADY non-NULL in SQLite!
        let ffp: Option<String> = db
            .reader()
            .query_row(
                "SELECT post_commit_files_fingerprint FROM sync_recovery_runs WHERE run_id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ffp.is_some(), "post_commit_files_fingerprint must be stored inside commit tx!");

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        let res = resume_recovery::<SimulatedProvider>(
            &db,
            &run_id,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(343_100),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::Completed);

        // Unchanged local rollback MUST succeed cleanly!
        rollback_recovery_run(&db, &run_id).unwrap();
        assert!(!dir.path().join("books/book-dune.epub").exists());
    }

    // (e) (R5 Finding 6b) Interrupt at `RollbackBoundary::BeforeDbRestore`,
    //     THEN modify a live `settings` row BEFORE calling `resume_recovery`!
    //     Early stale check MUST reject with `RollbackRejectedStale` AND reset
    //     the `RollingBack` journal back to its pre-rollback SQLite phase so
    //     `detect_local_evidence` is NOT stuck forever!
    {
        let (dir, db) = new_db();
        let req_e = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev =
            preview_recovery::<SimulatedProvider>(&db, &req_e, Some(&legacy_src), None).unwrap();
        let rep = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_e,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(344_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();

        let mut interrupt_before_restore = |b: RollbackBoundary, _rid: &str| {
            if b == RollbackBoundary::BeforeDbRestore {
                Err("crash before DB restore".to_string())
            } else {
                Ok(())
            }
        };
        let _ = rollback_recovery_run_with_hook(
            &db,
            &rep.run_id,
            Some(&mut interrupt_before_restore),
        )
        .unwrap_err();
        assert!(detect_local_evidence(&db)
            .unwrap()
            .incomplete_recovery_run_ids
            .contains(&rep.run_id));

        // Now modify a live `settings` row BEFORE resuming!
        db.with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('live_before_resume', 'keep-me')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        drop(db);
        let db = Db::init(dir.path()).unwrap();
        let stale_err = resume_recovery::<SimulatedProvider>(
            &db,
            &rep.run_id,
            None,
            PublicationRuntimeMode::OfflineSimulator,
            None,
            Some(344_100),
        )
        .unwrap_err();
        assert!(matches!(stale_err, RecoveryError::RollbackRejectedStale { .. }));
        let val: String = db
            .reader()
            .query_row(
                "SELECT value FROM settings WHERE key = 'live_before_resume'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(val, "keep-me");
        assert!(
            detect_local_evidence(&db)
                .unwrap()
                .incomplete_recovery_run_ids
                .is_empty(),
            "early stale check when DB restore never started must reset RollingBack journal!"
        );
    }

    // (f) (R6 Finding 2) Two local-only runs A and B with the same book paths
    //     and a `settings` change between A and B. Substituting A's valid
    //     journal for B's (both unmodified AND with `run_id` forged to B while
    //     pointing at A's rollback dir/manifest!) MUST be rejected with
    //     `RollbackVerificationFailed`, keeping the setting intact!
    {
        let (dir, db) = new_db();
        let req_f = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a =
            preview_recovery::<SimulatedProvider>(&db, &req_f, Some(&legacy_src), None).unwrap();
        let rep_a = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_f.clone(),
                expected_preview_fingerprint: prev_a.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(345_000),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();

        // Change a `settings` row between run A and run B!
        db.with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('between_a_b', 'keep-this-setting')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let prev_b =
            preview_recovery::<SimulatedProvider>(&db, &req_f, Some(&legacy_src), None).unwrap();
        let rep_b = commit_recovery::<SimulatedProvider>(
            &db,
            &RecoveryConfirmation {
                request: req_f,
                expected_preview_fingerprint: prev_b.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: false,
                now_ms: Some(345_500),
            },
            Some(&legacy_src),
            None,
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();

        let journal_a_path = dir
            .path()
            .join(format!(".sync-recovery/runs/{}/journal.json", rep_a.run_id));
        let journal_b_path = dir
            .path()
            .join(format!(".sync-recovery/runs/{}/journal.json", rep_b.run_id));
        let journal_a_bytes = fs::read(&journal_a_path).unwrap();

        // 1. Direct substitution of A's valid journal into B's run directory -> rejected!
        fs::write(&journal_b_path, &journal_a_bytes).unwrap();
        let err1 = rollback_recovery_run(&db, &rep_b.run_id).unwrap_err();
        assert!(
            matches!(err1, RecoveryError::RollbackVerificationFailed { .. }),
            "substituted journal from run A must be rejected, got: {err1:?}"
        );

        // 2. Even if `run_id` inside the substituted journal is forged to B's
        //    run_id while pointing to A's rollback dir/manifest -> rejected!
        let mut forged: serde_json::Value = serde_json::from_slice(&journal_a_bytes).unwrap();
        forged["run_id"] = serde_json::Value::String(rep_b.run_id.clone());
        fs::write(&journal_b_path, serde_json::to_vec_pretty(&forged).unwrap()).unwrap();
        let err2 = rollback_recovery_run(&db, &rep_b.run_id).unwrap_err();
        assert!(
            matches!(err2, RecoveryError::RollbackVerificationFailed { .. }),
            "journal pointing at run A's rollback dir/manifest must be rejected, got: {err2:?}"
        );

        // Setting written between A and B MUST survive completely intact!
        let setting: String = db
            .reader()
            .query_row(
                "SELECT value FROM settings WHERE key = 'between_a_b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(setting, "keep-this-setting");
    }
}

#[test]
fn r4_finding_8_bounded_png_validation_and_unsupported_gif_webp_unresolved() {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write as _;

    let crc32 = |data: &[u8]| -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    };
    let build_png = |w: u32, h: u32, bit_depth: u8, color_type: u8, interlace: u8, raw_scanlines: &[u8]| {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let push_chunk = |buf: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]| {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = buf.len();
            buf.extend_from_slice(ctype);
            buf.extend_from_slice(data);
            let crc = crc32(&buf[start..]);
            buf.extend_from_slice(&crc.to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, interlace]);
        push_chunk(&mut out, b"IHDR", &ihdr);
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw_scanlines).unwrap();
        let compressed = enc.finish().unwrap();
        push_chunk(&mut out, b"IDAT", &compressed);
        push_chunk(&mut out, b"IEND", &[]);
        out
    };

    // 1. Oversized PNG dimensions (20_000 x 20_000) rejected without unbounded inflate!
    let huge_dim_png = build_png(20_000, 20_000, 8, 2, 0, &[0, 1, 2, 3]);
    assert!(super::inventory::verify_readable_cover_bytes(&huge_dim_png).is_err());

    // 2. Interlaced PNG rejected fail-closed instead of accepting arbitrary scanlines!
    let interlaced_png = build_png(1, 1, 8, 2, 1, &[0, 1, 2, 3]);
    assert!(super::inventory::verify_readable_cover_bytes(&interlaced_png).is_err());

    // 3. Invalid PNG scanline filter byte (9 > 4) rejected!
    let bad_filter_png = build_png(1, 1, 8, 2, 0, &[9, 1, 2, 3]);
    assert!(super::inventory::verify_readable_cover_bytes(&bad_filter_png).is_err());

    // 4. Inflating PNG bomb (1x1 RGB expects 4 bytes, IDAT inflates to 64 KB!)
    //    MUST stop bounded at expected_bytes + 1 and fail!
    let bomb_png = build_png(1, 1, 8, 2, 0, &vec![0u8; 65_536]);
    assert!(super::inventory::verify_readable_cover_bytes(&bomb_png).is_err());

    // 5. Minimal GIF header + dimensions + trailer with NO image data rejected!
    let fake_gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x3B";
    assert!(super::inventory::verify_readable_cover_bytes(fake_gif).is_err());

    // 6. 16-byte RIFF/WEBP/VP8 header stub with no bitstream rejected!
    let fake_webp = b"RIFF\x08\x00\x00\x00WEBPVP8 ";
    assert!(super::inventory::verify_readable_cover_bytes(fake_webp).is_err());

    // 7. Surface as `UnresolvedItem::UnavailableCoverOriginal` in legacy inventory!
    let mut src = SimulatedLegacySource::new("r4-f8-bad-covers");
    let b_bytes = epub_bytes("r4-f8-book");
    src.insert_bytes("books/b1.epub", b_bytes).unwrap();
    src.insert_bytes("covers/b1.img", fake_webp.to_vec()).unwrap();
    let mut snap = LegacySnapshotState::default();
    snap.books.insert(
        "b1".to_string(),
        LegacyBookRow {
            title: "Book".to_string(),
            author: "Auth".to_string(),
            description: None,
            cover_path: Some("covers/b1.img".to_string()),
            file_path: "books/b1.epub".to_string(),
            format: "epub".to_string(),
            genre: None,
            pages: None,
            status: "unread".to_string(),
            progress: 0,
            current_cfi: None,
            created_at: 100,
            updated_at: 100,
            updated_by_device: "dev-a".to_string(),
            cover_data: None,
        },
    );
    src.insert_snapshot(
        "dev-a",
        &LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            device: "dev-a".to_string(),
            id: "01R4F80000000000000000SNPA".to_string(),
            generated_at: 200,
            truncated_before: None,
            state: snap,
        },
    )
    .unwrap();
    let inv = inventory_legacy_source(&src).unwrap();
    assert!(inv.unresolved.iter().any(|u| matches!(
        u,
        UnresolvedItem::UnavailableCoverOriginal { book_id, .. } if book_id == "b1"
    )));
}

// -----------------------------------------------------------------------------
// M4b × M5a integration tests (`IcloudProvider` + `ProtectionMode::ProviderManaged`)
// -----------------------------------------------------------------------------

fn build_m4b_icloud_provider(
    backend: std::sync::Arc<crate::sync::icloud::simulated_backend::InjectedIcloudBackend>,
    lib: &LibraryId,
    logical_account: &str,
    nonce: u64,
    staging_dir: std::path::PathBuf,
) -> crate::sync::icloud::IcloudProvider<
    crate::sync::icloud::simulated_backend::InjectedIcloudBackend,
> {
    use std::sync::Arc;

    use crate::sync::format::PROVIDER_MANAGED_DISCLOSURE_ID;
    use crate::sync::icloud::simulated_backend::SimulatedAccountToken;
    use crate::sync::icloud::{
        resolve_icloud_container, IcloudConsent, IcloudProvider, IcloudProviderConfig,
    };

    let consent = IcloudConsent::for_provider_managed_sync(PROVIDER_MANAGED_DISCLOSURE_ID).unwrap();
    let resolved = resolve_icloud_container(
        backend.as_ref(),
        false,
        &consent,
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    let bound_token = Arc::new(SimulatedAccountToken::new(logical_account, nonce));
    IcloudProvider::new(
        backend,
        resolved,
        lib.clone(),
        bound_token,
        staging_dir,
        IcloudProviderConfig::default(),
    )
    .unwrap()
}

fn dir_tree_sha256(root: &Path) -> Sha256Digest {
    use std::path::PathBuf;

    use sha2::{Digest, Sha256};

    fn walk(base: &Path, dir: &Path, entries: &mut Vec<(String, Vec<u8>)>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for p in children {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(base, &p, entries);
            } else if meta.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                entries.push((rel, fs::read(&p).unwrap()));
            }
        }
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Sha256::new();
    for (rel, bytes) in entries {
        h.update(rel.as_bytes());
        h.update(b"\x00");
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(&bytes);
    }
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Sha256Digest::parse_canonical(&format!("sha256:{hex}")).unwrap()
}

#[test]
fn m4b_icloud_provider_managed_baseline_round_trip_stale_client_reuse_and_pruning() {
    use std::sync::Arc;

    use crate::sync::capture::with_synced_tx;
    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::merge::{ReadingPosition, ReadingStatus};
    use crate::sync::publish::{ObjectMeta, ProviderError};

    let tmp = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud")).unwrap();
    let lib = LibraryId::parse("lib-m4b-m5a-sig").unwrap();
    let dest = DestinationKey::new("icloud", "acct-m4b-1", lib.clone()).unwrap();

    let (legacy_src, dune_bytes, dune_cover) = build_signature_legacy_source();
    let orig_legacy_fp = legacy_src.original_fingerprint();

    // Two independent simulated devices over the shared injected iCloud container.
    let backend_a = shared.device_backend(Some(SimulatedAccountToken::new("acct-m4b-1", 1)));
    let backend_b = shared.device_backend(Some(SimulatedAccountToken::new("acct-m4b-1", 2)));
    backend_b.set_auto_materialize_on_download(false);
    let mut prov_a = build_m4b_icloud_provider(
        Arc::clone(&backend_a),
        &lib,
        "acct-m4b-1",
        1,
        tmp.path().join("stage-a"),
    );
    let mut prov_b = build_m4b_icloud_provider(
        Arc::clone(&backend_b),
        &lib,
        "acct-m4b-1",
        2,
        tmp.path().join("stage-b"),
    );

    // 1. Device A previews `LegacyMigrateToV2` through real `IcloudProvider` in
    //    `ProtectionMode::ProviderManaged` + `PublicationRuntimeMode::Production`:
    //    STRICTLY zero writes to provider or originals.
    let (_dir_a, db_a) = new_db();
    let container_before_preview = dir_tree_sha256(shared.container_root());
    let req_a = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-m4b-1".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&prov_a)).unwrap();
    assert!(prev_a.can_commit, "blockers: {:?}", prev_a.blockers);
    assert!(prev_a.will_publish_new_baseline);
    assert_eq!(prov_a.metrics().put_requests, 0);
    assert_eq!(prov_a.metrics().delete_requests, 0);
    assert_eq!(
        dir_tree_sha256(shared.container_root()),
        container_before_preview
    );
    assert_eq!(legacy_src.original_fingerprint(), orig_legacy_fp);

    // 2. Device A commits migration: baseline and generation 1 stage in iCloud
    //    (`awaiting_remote_confirmation = true`, phase = `Publishing`) until
    //    the injected cloud confirms upload.
    let report_a = commit_recovery(
        &db_a,
        &RecoveryConfirmation {
            request: req_a.clone(),
            expected_preview_fingerprint: prev_a.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(10_000),
        },
        Some(&legacy_src),
        Some(&mut prov_a),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(report_a.phase, RecoveryRunPhase::Publishing);
    assert!(report_a.awaiting_remote_confirmation);
    assert!(matches!(
        report_a.baseline_put_outcome,
        Some(PutOutcome::Staged { .. })
    ));
    let baseline_key = report_a.baseline_object_key.clone().unwrap();
    let baseline_disk_path = shared
        .container_root()
        .join("Documents")
        .join(baseline_key.as_str());
    let baseline_raw = fs::read(&baseline_disk_path).unwrap();
    let baseline_str = String::from_utf8(baseline_raw.clone()).unwrap();
    assert!(baseline_str.contains("\"protection_mode\":\"provider_managed\""));
    assert!(!baseline_str.contains("dev-mac-a"));
    assert!(!baseline_str.contains("books/book-dune.epub"));

    // 3. Before cloud upload confirmation, an independent Device B MUST NOT see
    //    staged-only objects as confirmed remote state.
    let (dir_b, db_b) = new_db();
    write_device_json(dir_b.path(), "dev-mac-b");
    write_icloud_setting(dir_b.path(), true, Some("/ignored/other/path"));
    fs::write(dir_b.path().join("books/book-dune.epub"), &dune_bytes).unwrap();
    let deleted_bytes = epub_bytes("temporary-draft");
    fs::write(dir_b.path().join("books/book-deleted.epub"), &deleted_bytes).unwrap();
    insert_book_row(
        &db_b,
        "book-dune",
        "Dune",
        "Frank Herbert",
        "books/book-dune.epub",
        "epub",
        "reading",
        20,
        Some("epubcfi(/6/4!/2)"),
        1_000,
        2_000,
        "dev-mac-b",
        Some("covers/book-dune.img"),
        Some(&dune_cover),
    );
    set_book_desc_genre(&db_b, "book-dune", Some("Arrakis"), Some("Sci-Fi"));
    insert_book_row(
        &db_b,
        "book-deleted",
        "Temporary Draft",
        "Someone",
        "books/book-deleted.epub",
        "epub",
        "unread",
        0,
        None,
        1_500,
        1_500,
        "dev-mac-b",
        None,
        None,
    );
    insert_highlight_row(
        &db_b,
        "hl-shared",
        "book-dune",
        "epubcfi(/6/4!/2,/1:0,/1:12)",
        "yellow",
        Some("Fear is the mind-killer"),
        Some("I must not fear"),
        2_500,
        2_500,
        "dev-mac-a",
    );
    insert_highlight_row(
        &db_b,
        "hl-offline-b",
        "book-dune",
        "epubcfi(/6/6!/4,/1:0,/1:15)",
        "blue",
        Some("Offline insight on Device B"),
        Some("The spice must flow"),
        6_000,
        6_000,
        "dev-mac-b",
    );
    insert_pending_event(
        &db_b,
        "outbox-b-1",
        6_000,
        &LegacyEventBody::HighlightAdd(LegacyHighlightPayload {
            id: "hl-offline-b".to_string(),
            book_id: "book-dune".to_string(),
            cfi_range: "epubcfi(/6/6!/4,/1:0,/1:15)".to_string(),
            color: "blue".to_string(),
            note: Some("Offline insight on Device B".to_string()),
            text_content: Some("The spice must flow".to_string()),
        }),
    );

    let req_b = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-m4b-1".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let prev_b_unconfirmed = preview_recovery(&db_b, &req_b, None, Some(&prov_b)).unwrap();
    assert!(!prev_b_unconfirmed.can_commit);
    assert!(prev_b_unconfirmed
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::RemoteLibraryMissing { .. })));
    assert_eq!(prov_b.metrics().put_requests, 0);
    assert_eq!(prov_b.metrics().delete_requests, 0);

    // 4. Confirm uploads in the simulated cloud and resume Device A to `Completed`.
    assert!(shared.confirm_all_staged_uploads() > 0);
    let res_a = resume_recovery(
        &db_a,
        &report_a.run_id,
        Some(&mut prov_a),
        PublicationRuntimeMode::Production,
        Some("acct-m4b-1"),
        Some(20_000),
    )
    .unwrap();
    assert_eq!(res_a.final_phase, RecoveryRunPhase::Completed);
    assert!(res_a.baseline_confirmed);
    assert!(res_a.reconcile_report.as_ref().unwrap().verified_complete);

    // 5. Evicted `MigrationBaseline` placeholder on Device B MUST fail closed
    //    (NEVER treating an evicted baseline as absent) until materialized!
    backend_b.mark_evicted(&baseline_key);
    let prev_b_evicted = preview_recovery(&db_b, &req_b, None, Some(&prov_b)).unwrap();
    assert!(
        !prev_b_evicted.can_commit,
        "evicted MigrationBaseline placeholder must block commit"
    );
    assert!(prev_b_evicted.blockers.iter().any(|b| matches!(
        b,
        RecoveryBlocker::MissingOrDelayedBaseline { .. }
            | RecoveryBlocker::IncompleteRemoteState { .. }
    )));
    assert_eq!(prov_b.metrics().put_requests, 0);
    assert_eq!(prov_b.metrics().delete_requests, 0);

    // Materialize baseline on Device B -> preview succeeds with zero provider writes!
    backend_b.materialize_download(&baseline_key);
    prov_b.reset_metrics();
    let prev_b = preview_recovery(&db_b, &req_b, None, Some(&prov_b)).unwrap();
    assert!(prev_b.can_commit, "blockers: {:?}", prev_b.blockers);
    assert!(!prev_b.will_publish_new_baseline);
    assert_eq!(
        prev_b.established_or_joined_baseline_id,
        report_a.baseline_id
    );
    assert_eq!(prov_b.metrics().put_requests, 0);
    assert_eq!(prov_b.metrics().delete_requests, 0);

    // 6. Device B commits `JoinExistingV2` through `IcloudProvider`: reuses
    //    Device A's baseline with zero new baseline PUTs, converges at 80%,
    //    suppresses deleted book without resurrection, preserves 1 offline highlight.
    let report_b = commit_recovery(
        &db_b,
        &RecoveryConfirmation {
            request: req_b.clone(),
            expected_preview_fingerprint: prev_b.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(20_500),
        },
        None,
        Some(&mut prov_b),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert!(report_b.baseline_put_outcome.is_none());
    assert!(shared.confirm_all_staged_uploads() > 0);
    let res_b = resume_recovery(
        &db_b,
        &report_b.run_id,
        Some(&mut prov_b),
        PublicationRuntimeMode::Production,
        Some("acct-m4b-1"),
        Some(21_000),
    )
    .unwrap();
    assert_eq!(res_b.final_phase, RecoveryRunPhase::Completed);

    // Device A reconciles via `IcloudProvider` -> both converge identically!
    let tok_a = report_a.binding_token.clone().unwrap();
    let rec_a = reconcile(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        ReconcileTrigger::Manual,
        &ReconcileOptions {
            observed_account_id: Some("acct-m4b-1".to_string()),
            now_ms: Some(22_000),
            ..ReconcileOptions::default()
        },
    )
    .unwrap();
    assert!(rec_a.verified_complete);

    for (label, db) in [("device_a", &db_a), ("device_b", &db_b)] {
        let conn = db.reader();
        let book_ids: Vec<String> = {
            let mut s = conn.prepare("SELECT id FROM books ORDER BY id").unwrap();
            s.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(book_ids, vec!["book-dune".to_string()], "{label}");
        let progress: i64 = conn
            .query_row("SELECT progress FROM books WHERE id = 'book-dune'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(progress, 80, "{label}");
        let hl_ids: Vec<String> = {
            let mut s = conn
                .prepare("SELECT id FROM highlights ORDER BY id")
                .unwrap();
            s.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            hl_ids,
            vec!["hl-offline-b".to_string(), "hl-shared".to_string()],
            "{label}"
        );
    }

    // 7. Repeat join on Device B is a no-op with zero PUTs!
    prov_b.reset_metrics();
    let prev_b_repeat = preview_recovery(&db_b, &req_b, None, Some(&prov_b)).unwrap();
    assert!(prev_b_repeat.can_commit);
    assert!(prev_b_repeat.already_migrated_repeat_join);
    assert_eq!(prov_b.metrics().put_requests, 0);
    assert_eq!(prov_b.metrics().delete_requests, 0);

    // 8. Writer pruning across 5 confirmed generations through `IcloudProvider`
    //    prunes old manifests/chunks while leaving `MigrationBaseline` intact,
    //    and direct deletion of `MigrationBaseline` fails closed!
    let mut saw_pruned = false;
    for step in 0..4i64 {
        let new_prog = (81 + step) as u8;
        let cfi = format!("epubcfi(/6/20!/4/{step})");
        with_synced_tx(&db_a, |tx, ctx| {
            tx.execute(
                "UPDATE books SET progress = ?1, current_cfi = ?2, updated_at = ?3 WHERE id = 'book-dune'",
                params![new_prog as i64, cfi, 30_000 + step],
            )?;
            let pos =
                ReadingPosition::new(ReadingStatus::Reading, new_prog, Some(cfi.clone())).unwrap();
            ctx.record_reading_position(tx, "book-dune", pos)?;
            Ok(())
        })
        .unwrap();
        let _ = reconcile(
            &db_a,
            &tok_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some("acct-m4b-1".to_string()),
                now_ms: Some(30_000 + step),
                ..ReconcileOptions::default()
            },
        )
        .unwrap();
        assert!(shared.confirm_all_staged_uploads() > 0);
        let confirm_rec = reconcile(
            &db_a,
            &tok_a,
            PublicationRuntimeMode::Production,
            &mut prov_a,
            ReconcileTrigger::Manual,
            &ReconcileOptions {
                observed_account_id: Some("acct-m4b-1".to_string()),
                now_ms: Some(30_100 + step),
                ..ReconcileOptions::default()
            },
        )
        .unwrap();
        assert!(confirm_rec.verified_complete);
        if matches!(
            confirm_rec.prune,
            PruneOutcome::Pruned {
                ref deleted_manifests,
                ..
            } if !deleted_manifests.is_empty()
        ) {
            saw_pruned = true;
        }
    }
    let prune_res = prune_local_writer_history(
        &db_a,
        &tok_a,
        PublicationRuntimeMode::Production,
        &mut prov_a,
        40_000,
    )
    .unwrap();
    if matches!(
        prune_res,
        PruneOutcome::Pruned {
            ref deleted_manifests,
            ..
        } if !deleted_manifests.is_empty()
    ) {
        saw_pruned = true;
    }
    assert!(
        saw_pruned,
        "expected writer pruning to delete older manifests after 5 generations"
    );
    let expected_meta = ObjectMeta::from_bytes(&baseline_raw);
    assert_eq!(prov_a.head(&baseline_key).unwrap(), Some(expected_meta));
    assert_eq!(prov_a.get(&baseline_key).unwrap(), baseline_raw);
    assert!(matches!(
        prov_a.delete(&baseline_key),
        Err(ProviderError::LocalSource { .. })
    ));

    // 9. Sibling library discovery via `IcloudProvider` surfaces sibling IDs
    //    without `InvalidPrefix` and without auto-joining.
    let sib_dir = shared
        .container_root()
        .join("Documents/v2/libraries/lib-sibling-other/blobs");
    fs::create_dir_all(&sib_dir).unwrap();
    fs::write(
        sib_dir.join(
            "sha256-0000000000000000000000000000000000000000000000000000000000000000.bin",
        ),
        b"sibling-marker",
    )
    .unwrap();
    let prev_b_with_sib = preview_recovery(&db_b, &req_b, None, Some(&prov_b)).unwrap();
    assert_eq!(
        prev_b_with_sib.discovered_sibling_libraries,
        vec![LibraryId::parse("lib-sibling-other").unwrap()]
    );
    assert!(!prev_b_with_sib.can_commit);
    assert!(prev_b_with_sib
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::SiblingLibrariesDetected { .. })));

    // 10. Local-only copy-back contacts ZERO providers, leaves `capture_state`
    //     inactive and `sync_destinations` empty, and restores readable bytes.
    let (dir_local, db_local) = new_db();
    let req_local = PreviewRequest {
        scenario: RecoveryScenario::LegacyLocalCopyBack,
        destination: None,
        observed_account_id: None,
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let prev_local = preview_recovery::<
        crate::sync::icloud::IcloudProvider<
            crate::sync::icloud::simulated_backend::InjectedIcloudBackend,
        >,
    >(&db_local, &req_local, Some(&legacy_src), None)
    .unwrap();
    assert!(prev_local.can_commit, "blockers: {:?}", prev_local.blockers);
    let rep_local = commit_recovery::<
        crate::sync::icloud::IcloudProvider<
            crate::sync::icloud::simulated_backend::InjectedIcloudBackend,
        >,
    >(
        &db_local,
        &RecoveryConfirmation {
            request: req_local,
            expected_preview_fingerprint: prev_local.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: false,
            now_ms: Some(45_000),
        },
        Some(&legacy_src),
        None,
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(rep_local.phase, RecoveryRunPhase::Completed);
    assert!(rep_local.binding_token.is_none());
    assert_eq!(
        load_local_state(&db_local).unwrap().capture_state,
        CaptureState::Inactive
    );
    let dest_count: i64 = db_local
        .reader()
        .query_row("SELECT COUNT(*) FROM sync_destinations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dest_count, 0);
    assert_eq!(
        fs::read(dir_local.path().join("books/book-dune.epub")).unwrap(),
        dune_bytes
    );
    assert_eq!(legacy_src.original_fingerprint(), orig_legacy_fp);
}

#[test]
fn m4b_icloud_wrong_and_mixed_protection_mode_rejection() {
    use std::sync::Arc;

    use crate::sync::format::encode_writer_generation_with_mode;
    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::merge::{Replica, ReplicaState, WriterId};
    use crate::sync::publish::ProviderError;

    let tmp = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-modes")).unwrap();
    let lib = LibraryId::parse("lib-m4b-modes").unwrap();
    let dest = DestinationKey::new("icloud", "acct-modes", lib.clone()).unwrap();
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-modes", 1)));
    let mut prov = build_m4b_icloud_provider(
        Arc::clone(&backend),
        &lib,
        "acct-modes",
        1,
        tmp.path().join("stage-modes"),
    );

    let (legacy_src, _, _) = build_signature_legacy_source();
    let linv = inventory_legacy_source(&legacy_src).unwrap();

    // 1. Defense-in-depth: `IcloudProvider::put_immutable` directly rejects BOTH
    //    `unencrypted_test_draft` AND unknown/non-`provider_managed` baselines!
    let draft_baseline = build_migration_baseline(
        &lib,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &linv.library,
        &linv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    assert!(matches!(
        prov.put_immutable(&draft_baseline.object_key, &draft_baseline.bytes),
        Err(ProviderError::LocalSource { ref detail, .. })
            if detail == "draft_protection_mode_rejected_in_icloud_provider"
    ));

    let e2ee_bytes =
        br#"{"baseline_version":1,"format_version":2,"protection_mode":"e2ee_v99"}"#.to_vec();
    let e2ee_key =
        ObjectKey::migration_baseline(lib.clone(), Sha256Digest::from_bytes(&e2ee_bytes));
    assert!(matches!(
        prov.put_immutable(&e2ee_key, &e2ee_bytes),
        Err(ProviderError::LocalSource { ref detail, .. })
            if detail == "unsupported_protection_mode_in_icloud_provider"
    ));

    // 2. Request runtime/mode mismatches fail closed immediately with zero writes!
    let (_dir, db) = new_db();
    for (mode, rt) in [
        (
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::Production,
        ),
        (
            ProtectionMode::ProviderManaged,
            PublicationRuntimeMode::OfflineSimulator,
        ),
    ] {
        let bad_req = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-modes".to_string()),
            protection_mode: mode,
            runtime_mode: rt,
            explicit_baseline_selection: None,
        };
        assert!(matches!(
            preview_recovery(&db, &bad_req, None, Some(&prov)),
            Err(RecoveryError::Publish(_))
        ));
    }

    // 3. Mixed remote library case A: confirmed `ProviderManaged` writer PLUS
    //    a rogue confirmed `UnencryptedTestDraft` baseline injected on disk ->
    //    `preview_recovery` in `ProviderManaged`/`Production` MUST fail closed!
    let pm_writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let pm_gen = encode_writer_generation_with_mode(
        &lib,
        pm_writer,
        1,
        Replica::new(pm_writer, 0, ReplicaState::new())
            .unwrap()
            .state(),
        ProtectionMode::ProviderManaged,
    )
    .unwrap();
    let docs = shared.container_root().join("Documents");
    for ch in &pm_gen.chunks {
        let p = docs.join(ch.chunk_ref.object_key.as_str());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &ch.bytes).unwrap();
        shared.confirm_upload(&ch.chunk_ref.object_key);
    }
    let mp = docs.join(pm_gen.manifest_key.as_str());
    fs::create_dir_all(mp.parent().unwrap()).unwrap();
    fs::write(&mp, &pm_gen.manifest_bytes).unwrap();
    shared.confirm_upload(&pm_gen.manifest_key);

    let draft_b_path = docs.join(draft_baseline.object_key.as_str());
    fs::create_dir_all(draft_b_path.parent().unwrap()).unwrap();
    fs::write(&draft_b_path, &draft_baseline.bytes).unwrap();
    shared.confirm_upload(&draft_baseline.object_key);

    let req_prod = PreviewRequest {
        scenario: RecoveryScenario::JoinExistingV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-modes".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    prov.reset_metrics();
    let prev_mixed_a = preview_recovery(&db, &req_prod, None, Some(&prov)).unwrap();
    assert!(!prev_mixed_a.can_commit);
    assert!(prev_mixed_a
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::UnverifiableRemoteBaseline { .. })));
    assert_eq!(prov.metrics().put_requests, 0);
    assert_eq!(prov.metrics().delete_requests, 0);

    // 4. Mixed remote library case B: remove rogue draft baseline, install valid
    //    `ProviderManaged` baseline, AND inject a rogue `UnencryptedTestDraft`
    //    writer manifest -> `preview_recovery` MUST fail closed with
    //    `UnsupportedRemoteFormat`!
    fs::remove_file(&draft_b_path).unwrap();
    let pm_baseline = build_migration_baseline(
        &lib,
        ProtectionMode::ProviderManaged,
        PublicationRuntimeMode::Production,
        &linv.library,
        &linv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    let pm_b_path = docs.join(pm_baseline.object_key.as_str());
    fs::write(&pm_b_path, &pm_baseline.bytes).unwrap();
    shared.confirm_upload(&pm_baseline.object_key);

    let draft_writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let draft_gen = encode_writer_generation_with_mode(
        &lib,
        draft_writer,
        1,
        Replica::new(draft_writer, 0, ReplicaState::new())
            .unwrap()
            .state(),
        ProtectionMode::UnencryptedTestDraft,
    )
    .unwrap();
    for ch in &draft_gen.chunks {
        let p = docs.join(ch.chunk_ref.object_key.as_str());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &ch.bytes).unwrap();
        shared.confirm_upload(&ch.chunk_ref.object_key);
    }
    let dmp = docs.join(draft_gen.manifest_key.as_str());
    fs::create_dir_all(dmp.parent().unwrap()).unwrap();
    fs::write(&dmp, &draft_gen.manifest_bytes).unwrap();
    shared.confirm_upload(&draft_gen.manifest_key);

    prov.reset_metrics();
    let prev_mixed_b = preview_recovery(&db, &req_prod, None, Some(&prov)).unwrap();
    assert!(!prev_mixed_b.can_commit);
    assert!(prev_mixed_b
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::UnsupportedRemoteFormat { .. })));
    assert_eq!(prov.metrics().put_requests, 0);
    assert_eq!(prov.metrics().delete_requests, 0);
}

#[test]
fn m4b_combined_018_upgrade_restart_worker_disabled_mcp_and_rollback_protections() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::error::AppResult;
    use crate::host::{boot, BootConfig, ShellHost};
    use crate::sync::capture::with_synced_tx;
    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::worker::WorkerState;

    struct NoopHost;
    impl ShellHost for NoopHost {
        fn emit(&self, _event: &str, _payload: serde_json::Value) {}
        fn emit_to(&self, _window: &str, _event: &str, _payload: serde_json::Value) {}
        fn open_url(&self, _url: &str) -> AppResult<()> {
            Ok(())
        }
        fn reveal_path(&self, _path: &Path) -> AppResult<()> {
            Ok(())
        }
    }

    let tmp = TempDir::new().unwrap();
    let app_base = tmp.path().join("appdata");
    let dev_data_dir = crate::paths::resolve_data_dir_from_base(&app_base, true);
    fs::create_dir_all(dev_data_dir.join("books")).unwrap();
    fs::create_dir_all(dev_data_dir.join("covers")).unwrap();

    // 1. Seed a real populated SQLite v17 profile under disposable dev data dir.
    let seed_epub = epub_bytes("v17-upgrade-book");
    let seed_cover = png_bytes("v17-upgrade-cover");
    fs::write(dev_data_dir.join("books/b-v17.epub"), &seed_epub).unwrap();
    fs::write(dev_data_dir.join("covers/b-v17.img"), &seed_cover).unwrap();
    {
        let conn = Connection::open(dev_data_dir.join("quill.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=OFF;")
            .unwrap();
        Db::run_migrations_up_to(&conn, 17).unwrap();
        conn.execute(
            "INSERT INTO books
             (id, title, author, description, cover_path, file_path, format, genre, pages,
              status, progress, current_cfi, created_at, updated_at, cover_data)
             VALUES ('b-v17', 'V17 Preserved', 'Auth', NULL, 'covers/b-v17.img',
                     'books/b-v17.epub', 'epub', NULL, NULL, 'reading', 42, 'epubcfi(/6/4!)',
                     1000, 2000, ?1)",
            params![seed_cover.as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at)
             VALUES ('hl-v17', 'b-v17', 'epubcfi(/6/4!/2)', 'green', 'Keep me', 'V17 Quote', 1100, 2100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _tombstones (entity, id, ts) VALUES ('books', 'b-old-del', 1500)",
            [],
        )
        .unwrap();
    }

    // 2. First `host::boot` with `is_dev: true` upgrades v17 -> v18, preserves
    //    all data, keeps sync disabled by default and M4b worker `Disabled`.
    let boot_cfg = BootConfig {
        app_data_base_dir: app_base.clone(),
        log_dir: tmp.path().join("logs"),
        is_dev: true,
        mcp_binary_path: tmp.path().join("quill-mcp"),
        pdfium_path: None,
        dict_path: None,
        expected_identity: None,
    };
    let core1 = boot(boot_cfg.clone(), Arc::new(NoopHost)).unwrap();
    assert_eq!(core1.db.schema_version(), 18);
    assert_eq!(core1.sync_worker.status().state, WorkerState::Disabled);
    assert_eq!(
        load_local_state(&core1.db).unwrap().capture_state,
        CaptureState::Inactive
    );
    {
        let conn = core1.db.reader();
        let (title, progress, cov): (String, i64, Vec<u8>) = conn
            .query_row(
                "SELECT title, progress, cover_data FROM books WHERE id = 'b-v17'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "V17 Preserved");
        assert_eq!(progress, 42);
        assert_eq!(cov, seed_cover);
        let tomb_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _tombstones WHERE entity = 'books' AND id = 'b-old-del'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tomb_cnt, 1);
        for tbl in [
            "sync_destinations",
            "sync_recovery_runs",
            "sync_migration_baselines",
        ] {
            let cnt: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {tbl}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(cnt, 0, "{tbl} must be empty after upgrade");
        }
    }
    // Inactive capture must NOT wake M4b's local sync edit hook on v18.
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hook_hits_clone = Arc::clone(&hook_hits);
    core1
        .db
        .set_local_sync_edit_hook(Some(Arc::new(move || {
            hook_hits_clone.fetch_add(1, Ordering::SeqCst);
        })));
    with_synced_tx(&core1.db, |tx, ctx| {
        tx.execute(
            "UPDATE books SET title = 'V17 Hook Check', updated_at = 2500 WHERE id = 'b-v17'",
            [],
        )?;
        ctx.record_book_title(tx, "b-v17", "V17 Hook Check".to_string())?;
        Ok(())
    })
    .unwrap();
    assert_eq!(hook_hits.load(Ordering::SeqCst), 0);
    core1.shutdown();
    drop(core1);

    // 3. Restart on the upgraded v18 profile: stays at v18, worker stays Disabled,
    //    all data and files preserved.
    let core2 = boot(boot_cfg, Arc::new(NoopHost)).unwrap();
    assert_eq!(core2.db.schema_version(), 18);
    assert_eq!(core2.sync_worker.status().state, WorkerState::Disabled);
    assert_eq!(
        fs::read(dev_data_dir.join("books/b-v17.epub")).unwrap(),
        seed_epub
    );

    // 4. Preview against `IcloudProvider` (`ProviderManaged`, `Production`),
    //    inject a concurrent standalone SQLite/MCP write -> `commit_recovery`
    //    MUST fail closed with `StalePreview` and zero provider writes!
    let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-comb")).unwrap();
    let lib = LibraryId::parse("lib-m4b-combined").unwrap();
    let dest = DestinationKey::new("icloud", "acct-comb", lib.clone()).unwrap();
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-comb", 1)));
    let mut prov = build_m4b_icloud_provider(
        Arc::clone(&backend),
        &lib,
        "acct-comb",
        1,
        tmp.path().join("stage-comb"),
    );

    let (legacy_src, _, _) = build_signature_legacy_source();
    let orig_legacy_fp = legacy_src.original_fingerprint();
    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-comb".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let stale_prev = preview_recovery(&core2.db, &req, Some(&legacy_src), Some(&prov)).unwrap();
    assert!(stale_prev.can_commit, "blockers: {:?}", stale_prev.blockers);

    // Concurrent standalone MCP writer edits `quill.db` via a separate Connection.
    {
        let mcp_conn = Connection::open(dev_data_dir.join("quill.db")).unwrap();
        mcp_conn
            .execute(
                "UPDATE highlights SET note = 'MCP concurrent note', updated_at = 3000 WHERE id = 'hl-v17'",
                [],
            )
            .unwrap();
    }
    prov.reset_metrics();
    let err = commit_recovery(
        &core2.db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: stale_prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(40_000),
        },
        Some(&legacy_src),
        Some(&mut prov),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::StalePreview { .. }));
    assert_eq!(prov.metrics().put_requests, 0);
    assert_eq!(legacy_src.original_fingerprint(), orig_legacy_fp);

    // 5. Fresh preview + commit via `IcloudProvider` + confirm + resume ->
    //    then a post-commit standalone MCP edit MUST cause `rollback_recovery_run`
    //    to fail closed with `RollbackRejectedStale`, preserving the MCP edit,
    //    active files, verified rollback backup, and legacy originals!
    let fresh_prev = preview_recovery(&core2.db, &req, Some(&legacy_src), Some(&prov)).unwrap();
    assert!(fresh_prev.can_commit, "blockers: {:?}", fresh_prev.blockers);
    let committed = commit_recovery(
        &core2.db,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: fresh_prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(45_000),
        },
        Some(&legacy_src),
        Some(&mut prov),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert!(shared.confirm_all_staged_uploads() > 0);
    let resumed = resume_recovery(
        &core2.db,
        &committed.run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-comb"),
        Some(50_000),
    )
    .unwrap();
    assert_eq!(resumed.final_phase, RecoveryRunPhase::Completed);

    // Standalone MCP edit AFTER recovery commit!
    {
        let mcp_conn = Connection::open(dev_data_dir.join("quill.db")).unwrap();
        mcp_conn
            .execute(
                "UPDATE highlights SET note = 'MCP post-commit edit', updated_at = 60000 WHERE id = 'hl-v17'",
                [],
            )
            .unwrap();
    }
    let rb_err = rollback_recovery_run(&core2.db, &committed.run_id).unwrap_err();
    assert!(matches!(rb_err, RecoveryError::RollbackRejectedStale { .. }));
    let surviving_note: String = core2
        .db
        .reader()
        .query_row(
            "SELECT note FROM highlights WHERE id = 'hl-v17'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(surviving_note, "MCP post-commit edit");
    assert!(dev_data_dir
        .join(&committed.rollback_rel_dir)
        .join("manifest.json")
        .exists());
    assert_eq!(legacy_src.original_fingerprint(), orig_legacy_fp);

    // Verify M4b's post-commit `local_sync_edit_hook` fires once capture is active!
    let active_hook_hits = Arc::new(AtomicUsize::new(0));
    let active_hook_clone = Arc::clone(&active_hook_hits);
    core2
        .db
        .set_local_sync_edit_hook(Some(Arc::new(move || {
            active_hook_clone.fetch_add(1, Ordering::SeqCst);
        })));
    with_synced_tx(&core2.db, |tx, ctx| {
        tx.execute(
            "UPDATE books SET title = 'V17 Active Hook', updated_at = 65000 WHERE id = 'b-v17'",
            [],
        )?;
        ctx.record_book_title(tx, "b-v17", "V17 Active Hook".to_string())?;
        Ok(())
    })
    .unwrap();
    assert_eq!(active_hook_hits.load(Ordering::SeqCst), 1);

    core2.shutdown();
}

#[test]
fn m4b_review_finding_1_paused_icloud_destination_blocks_fresh_binding_across_accounts() {
    use std::sync::Arc;

    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::publish::{DestinationStatus, DurablePublishError};

    let tmp = TempDir::new().unwrap();
    let shared_b = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-b")).unwrap();
    let lib_a = LibraryId::parse("lib-paused-a").unwrap();
    let lib_b = LibraryId::parse("lib-fresh-b").unwrap();
    let dest_a = DestinationKey::new("icloud", "acct-a", lib_a).unwrap();
    let dest_b = DestinationKey::new("icloud", "acct-b", lib_b.clone()).unwrap();

    let backend_b = shared_b.device_backend(Some(SimulatedAccountToken::new("acct-b", 1)));
    let mut prov_b = build_m4b_icloud_provider(
        Arc::clone(&backend_b),
        &lib_b,
        "acct-b",
        1,
        tmp.path().join("stage-b"),
    );

    for paused_status in [
        DestinationStatus::PausedAccountMismatch,
        DestinationStatus::PausedUnsupported,
    ] {
        let (dir, db) = new_db();
        let epub = epub_bytes("paused-account-book");
        fs::write(dir.path().join("books/b-a.epub"), &epub).unwrap();
        insert_book_row(
            &db,
            "b-a",
            "Account A Book",
            "Author A",
            "books/b-a.epub",
            "epub",
            "reading",
            35,
            Some("epubcfi(/6/4!)"),
            1_000,
            2_000,
            "dev-a",
            None,
            None,
        );

        // Seed a paused iCloud A row with ZERO staged generations (e.g., paused before first PUT).
        db.with_tx(|tx| {
            tx.execute(
                "INSERT INTO sync_destinations
                   (provider, account_id, library_id, binding_epoch, status, is_active,
                    protection_mode, pause_reason, last_synced_state_digest, updated_at)
                 VALUES (?1, ?2, ?3, 1, ?4, 0, 'provider_managed', 'paused before publish', NULL, 2500)",
                params![
                    dest_a.provider,
                    dest_a.account_id,
                    dest_a.library_id.as_str(),
                    paused_status.as_str(),
                ],
            )?;
            Ok(())
        })
        .unwrap();

        let db_fp_before = {
            let conn = db.reader();
            super::inventory::compute_rollback_guard_db_fingerprint_on(&conn, None).unwrap()
        };

        // 1. Preview `EmptyDestination` for iCloud B MUST block!
        let req_b = PreviewRequest {
            scenario: RecoveryScenario::EmptyDestination,
            destination: Some(dest_b.clone()),
            observed_account_id: Some("acct-b".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        prov_b.reset_metrics();
        let prev_b = preview_recovery(&db, &req_b, None, Some(&prov_b)).unwrap();
        assert!(
            !prev_b.can_commit,
            "paused {} row must block fresh iCloud B preview",
            paused_status.as_str()
        );
        assert!(prev_b.blockers.iter().any(|b| matches!(
            b,
            RecoveryBlocker::PausedDestinationBlocksBinding {
                provider,
                account_id,
                status,
                ..
            } if provider == "icloud"
                && account_id == "acct-a"
                && status == paused_status.as_str()
        )));

        // 2. Commit against that blocked preview MUST fail closed with zero PUTs and intact A!
        let err = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req_b.clone(),
                expected_preview_fingerprint: prev_b.preview_fingerprint.clone(),
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(3_000),
            },
            None,
            Some(&mut prov_b),
            &CancellationToken::new(),
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::Blocked { .. }));

        // 3. Even if iCloud A became paused BETWEEN preview and commit (simulated
        //    via `AfterRollbackVerified` hook), the atomic binding transaction MUST
        //    refuse with `DestinationPaused` (or `StalePreview`), leaving A & bytes intact
        //    and sending ZERO PUTs to B!
        assert_eq!(prov_b.metrics().put_requests, 0);
        let db_fp_after = {
            let conn = db.reader();
            super::inventory::compute_rollback_guard_db_fingerprint_on(&conn, None).unwrap()
        };
        assert_eq!(db_fp_after, db_fp_before);
        assert_eq!(fs::read(dir.path().join("books/b-a.epub")).unwrap(), epub);
        let dest_b_row = crate::sync::publish::load_destination(&db, &dest_b).unwrap();
        assert!(dest_b_row.is_none());

        // Direct atomic check of `bind_destination_in_tx`: temporarily flip A to
        // disconnected for preview, then pause A inside the `AfterRollbackVerified`
        // boundary BEFORE SQLite commit — verify commit refuses and never binds B!
        db.with_tx(|tx| {
            tx.execute(
                "UPDATE sync_destinations SET status = 'disconnected'
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                params![dest_a.provider, dest_a.account_id, dest_a.library_id.as_str()],
            )?;
            Ok(())
        })
        .unwrap();
        let prev_clean = preview_recovery(&db, &req_b, None, Some(&prov_b)).unwrap();
        assert!(prev_clean.can_commit, "blockers: {:?}", prev_clean.blockers);

        // Also test the atomic binding transaction directly while A is paused.
        db.with_tx(|tx| {
            tx.execute(
                "UPDATE sync_destinations SET status = ?1
                 WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4",
                params![
                    paused_status.as_str(),
                    dest_a.provider,
                    dest_a.account_id,
                    dest_a.library_id.as_str(),
                ],
            )?;
            Ok(())
        })
        .unwrap();
        let direct_err = db
            .with_tx(|tx| {
                match super::executor::bind_destination_in_tx(
                    tx,
                    &dest_b,
                    ProtectionMode::ProviderManaged,
                    None,
                    4_000,
                ) {
                    Ok(_) => panic!("bind_destination_in_tx must reject paused provider row"),
                    Err(RecoveryError::DurablePublish(DurablePublishError::DestinationPaused {
                        status,
                        ..
                    })) => {
                        assert_eq!(status, paused_status);
                        Ok(())
                    }
                    Err(other) => panic!("unexpected error: {other:?}"),
                }
            });
        assert!(direct_err.is_ok());
        assert!(crate::sync::publish::load_destination(&db, &dest_b)
            .unwrap()
            .is_none());
        assert_eq!(prov_b.metrics().put_requests, 0);
    }
}

#[test]
fn m4b_review_finding_2_draft_runtime_on_icloud_provider_rejected_before_binding_or_transfer() {
    use std::sync::Arc;

    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::publish::ProviderError;

    let tmp = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-draft-rt")).unwrap();
    let lib = LibraryId::parse("lib-draft-on-icloud").unwrap();
    let dest = DestinationKey::new("icloud", "acct-draft-rt", lib.clone()).unwrap();
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-draft-rt", 1)));
    let mut icloud_prov = build_m4b_icloud_provider(
        Arc::clone(&backend),
        &lib,
        "acct-draft-rt",
        1,
        tmp.path().join("stage-draft-rt"),
    );

    // Populated local DB with a real EPUB book so an unguarded commit would try
    // to upload the blob before metadata rejection!
    let (dir, db) = new_db();
    let book_bytes = epub_bytes("draft-on-icloud-book");
    fs::write(dir.path().join("books/b-local.epub"), &book_bytes).unwrap();
    insert_book_row(
        &db,
        "b-local",
        "Local Book",
        "Author",
        "books/b-local.epub",
        "epub",
        "reading",
        10,
        None,
        1_000,
        2_000,
        "dev-local",
        None,
        None,
    );
    let db_fp_before = {
        let conn = db.reader();
        super::inventory::compute_rollback_guard_db_fingerprint_on(&conn, None).unwrap()
    };
    let container_before = dir_tree_sha256(shared.container_root());

    let req_draft_sim = PreviewRequest {
        scenario: RecoveryScenario::EmptyDestination,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-draft-rt".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };

    // 1. Preview MUST fail closed on `IcloudProvider` with zero PUTs!
    let prev_err = preview_recovery(&db, &req_draft_sim, None, Some(&icloud_prov)).unwrap_err();
    assert!(matches!(
        prev_err,
        RecoveryError::Provider(ProviderError::LocalSource { ref detail, .. })
            if detail == "draft_or_simulator_runtime_rejected_by_icloud_provider"
    ));

    // 2. Commit MUST fail closed BEFORE binding, capture activation, or any blob PUT!
    let commit_err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_draft_sim.clone(),
            expected_preview_fingerprint: Sha256Digest::from_bytes(b"unused"),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(5_000),
        },
        None,
        Some(&mut icloud_prov),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(
        commit_err,
        RecoveryError::Provider(ProviderError::LocalSource { ref detail, .. })
            if detail == "draft_or_simulator_runtime_rejected_by_icloud_provider"
    ));

    // SQLite 100% unchanged, capture still Inactive, zero destinations, zero PUTs!
    let db_fp_after = {
        let conn = db.reader();
        super::inventory::compute_rollback_guard_db_fingerprint_on(&conn, None).unwrap()
    };
    assert_eq!(db_fp_after, db_fp_before);
    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
    assert!(load_active_destination(&db).unwrap().is_none());
    assert!(load_recovery_runs(&db).unwrap().is_empty());
    assert_eq!(icloud_prov.metrics().put_requests, 0);
    assert_eq!(dir_tree_sha256(shared.container_root()), container_before);

    // 3. Resume on a draft-mode run using `IcloudProvider` MUST also fail closed
    //    with zero PUTs, while the ordinary offline `SimulatedProvider` still succeeds!
    let mut sim_prov = SimulatedProvider::new();
    let sim_prev = preview_recovery(&db, &req_draft_sim, None, Some(&sim_prov)).unwrap();
    assert!(sim_prev.can_commit, "blockers: {:?}", sim_prev.blockers);

    let mut interrupted_run_id = String::new();
    let mut hook = |b: RecoveryBoundary, rid: &str| {
        if b == RecoveryBoundary::AfterDbCommitBeforePublish {
            interrupted_run_id = rid.to_string();
            return Err("interrupt before publish".to_string());
        }
        Ok(())
    };
    let int_err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req_draft_sim,
            expected_preview_fingerprint: sim_prev.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(6_000),
        },
        None,
        Some(&mut sim_prov),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        Some(&mut hook),
        None,
    )
    .unwrap_err();
    assert!(matches!(int_err, RecoveryError::InterruptedAtBoundary { .. }));
    assert!(!interrupted_run_id.is_empty());

    // Resuming that draft run against `IcloudProvider` fails closed with zero PUTs!
    let res_err = resume_recovery(
        &db,
        &interrupted_run_id,
        Some(&mut icloud_prov),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-draft-rt"),
        Some(7_000),
    )
    .unwrap_err();
    assert!(matches!(
        res_err,
        RecoveryError::Provider(ProviderError::LocalSource { ref detail, .. })
            if detail == "draft_or_simulator_runtime_rejected_by_icloud_provider"
    ));
    assert_eq!(icloud_prov.metrics().put_requests, 0);
    assert_eq!(dir_tree_sha256(shared.container_root()), container_before);

    // Resuming the same draft run against ordinary `SimulatedProvider` succeeds!
    let res_sim = resume_recovery(
        &db,
        &interrupted_run_id,
        Some(&mut sim_prov),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-draft-rt"),
        Some(7_500),
    )
    .unwrap();
    assert_eq!(res_sim.final_phase, RecoveryRunPhase::Publishing);
    sim_prov.confirm_all_staged().unwrap();
    let res_sim_done = resume_recovery(
        &db,
        &interrupted_run_id,
        Some(&mut sim_prov),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-draft-rt"),
        Some(8_000),
    )
    .unwrap();
    assert_eq!(res_sim_done.final_phase, RecoveryRunPhase::Completed);
}

#[test]
fn m4b_review_finding_3_mixed_or_competing_remote_state_after_commit_interrupt_refused_before_put()
{
    use std::sync::Arc;

    use crate::sync::format::encode_writer_generation_with_mode;
    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };
    use crate::sync::merge::{Replica, ReplicaState, WriterId};

    let tmp = TempDir::new().unwrap();
    let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-mid-mix")).unwrap();
    let lib = LibraryId::parse("lib-m4b-mid-mix").unwrap();
    let dest = DestinationKey::new("icloud", "acct-mid-mix", lib.clone()).unwrap();
    let backend = shared.device_backend(Some(SimulatedAccountToken::new("acct-mid-mix", 1)));
    let mut prov = build_m4b_icloud_provider(
        Arc::clone(&backend),
        &lib,
        "acct-mid-mix",
        1,
        tmp.path().join("stage-mid-mix"),
    );

    let (legacy_src, _, _) = build_signature_legacy_source();
    let linv = inventory_legacy_source(&legacy_src).unwrap();
    let (dir, db) = new_db();

    let req = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest.clone()),
        observed_account_id: Some("acct-mid-mix".to_string()),
        protection_mode: ProtectionMode::ProviderManaged,
        runtime_mode: PublicationRuntimeMode::Production,
        explicit_baseline_selection: None,
    };
    let prev = preview_recovery(&db, &req, Some(&legacy_src), Some(&prov)).unwrap();
    assert!(prev.can_commit, "blockers: {:?}", prev.blockers);

    // Interrupt immediately after SQLite commit BEFORE the first remote PUT.
    let mut run_id = String::new();
    let mut hook = |b: RecoveryBoundary, rid: &str| {
        if b == RecoveryBoundary::AfterDbCommitBeforePublish {
            run_id = rid.to_string();
            return Err("interrupt before publish".to_string());
        }
        Ok(())
    };
    let err = commit_recovery(
        &db,
        &RecoveryConfirmation {
            request: req.clone(),
            expected_preview_fingerprint: prev.preview_fingerprint.clone(),
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(10_000),
        },
        Some(&legacy_src),
        Some(&mut prov),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        Some(&mut hook),
        None,
    )
    .unwrap_err();
    assert!(matches!(err, RecoveryError::InterruptedAtBoundary { .. }));
    assert_eq!(prov.metrics().put_requests, 0);

    let run_record = load_recovery_runs(&db)
        .unwrap()
        .into_iter()
        .find(|r| r.run_id == run_id)
        .unwrap();
    assert_eq!(run_record.phase, RecoveryRunPhase::DbCommitted);
    let expected_own_key = ObjectKey::migration_baseline(
        lib.clone(),
        prev.established_or_joined_baseline_id.clone().unwrap(),
    );
    let docs = shared.container_root().join("Documents");
    let own_baseline_path = docs.join(expected_own_key.as_str());
    assert!(!own_baseline_path.exists());

    // Subcase A: Inject a confirmed rogue `unencrypted_test_draft` baseline under `migrations/`.
    let draft_baseline = build_migration_baseline(
        &lib,
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
        &linv.library,
        &linv.writer_coverage,
        &BTreeMap::new(),
    )
    .unwrap();
    let draft_b_path = docs.join(draft_baseline.object_key.as_str());
    fs::create_dir_all(draft_b_path.parent().unwrap()).unwrap();
    fs::write(&draft_b_path, &draft_baseline.bytes).unwrap();
    shared.confirm_upload(&draft_baseline.object_key);

    prov.reset_metrics();
    let err_a = resume_recovery(
        &db,
        &run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(11_000),
    )
    .unwrap_err();
    assert!(matches!(err_a, RecoveryError::CorruptState(_)), "{err_a:?}");
    assert_eq!(prov.metrics().put_requests, 0);
    assert!(!own_baseline_path.exists());
    let rec_a = load_recovery_runs(&db)
        .unwrap()
        .into_iter()
        .find(|r| r.run_id == run_id)
        .unwrap();
    assert_eq!(rec_a.phase, RecoveryRunPhase::DbCommitted);
    assert!(dir
        .path()
        .join(rec_a.rollback_rel_dir.as_ref().unwrap())
        .join("manifest.json")
        .exists());

    // Subcase B: Replace with a confirmed competing incompatible `provider_managed` baseline!
    fs::remove_file(&draft_b_path).unwrap();
    let competing_baseline = build_migration_baseline(
        &lib,
        ProtectionMode::ProviderManaged,
        PublicationRuntimeMode::Production,
        &super::inventory::MaterializedLibrary::default(),
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();
    assert_ne!(competing_baseline.baseline_id, prev.established_or_joined_baseline_id.clone().unwrap());
    let comp_b_path = docs.join(competing_baseline.object_key.as_str());
    fs::write(&comp_b_path, &competing_baseline.bytes).unwrap();
    shared.confirm_upload(&competing_baseline.object_key);

    prov.reset_metrics();
    let err_b = resume_recovery(
        &db,
        &run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(12_000),
    )
    .unwrap_err();
    assert!(matches!(err_b, RecoveryError::CorruptState(_)), "{err_b:?}");
    assert_eq!(prov.metrics().put_requests, 0);
    assert!(!own_baseline_path.exists());
    assert_eq!(
        load_recovery_runs(&db)
            .unwrap()
            .into_iter()
            .find(|r| r.run_id == run_id)
            .unwrap()
            .phase,
        RecoveryRunPhase::DbCommitted
    );

    // Subcase C: Remove competing baseline and inject a confirmed rogue `unencrypted_test_draft`
    // writer gen 1 under `writers/` -> MUST also refuse BEFORE uploading our baseline!
    // ALSO add a valid complete `provider_managed` gen 2 for the EXACT SAME `rogue_writer`
    // ABOVE draft gen 1 -> preflight AND preview MUST still reject mixed modes with ZERO PUTs!
    fs::remove_file(&comp_b_path).unwrap();
    let rogue_writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let draft_gen = encode_writer_generation_with_mode(
        &lib,
        rogue_writer,
        1,
        Replica::new(rogue_writer, 0, ReplicaState::new())
            .unwrap()
            .state(),
        ProtectionMode::UnencryptedTestDraft,
    )
    .unwrap();
    let mut rogue_paths = Vec::new();
    for ch in &draft_gen.chunks {
        let p = docs.join(ch.chunk_ref.object_key.as_str());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &ch.bytes).unwrap();
        shared.confirm_upload(&ch.chunk_ref.object_key);
        rogue_paths.push(p);
    }
    let mp = docs.join(draft_gen.manifest_key.as_str());
    fs::create_dir_all(mp.parent().unwrap()).unwrap();
    fs::write(&mp, &draft_gen.manifest_bytes).unwrap();
    shared.confirm_upload(&draft_gen.manifest_key);
    rogue_paths.push(mp);

    // Add valid complete `provider_managed` generation 2 for the SAME writer above draft gen 1!
    let managed_gen2 = encode_writer_generation_with_mode(
        &lib,
        rogue_writer,
        2,
        Replica::new(rogue_writer, 0, ReplicaState::new())
            .unwrap()
            .state(),
        ProtectionMode::ProviderManaged,
    )
    .unwrap();
    for ch in &managed_gen2.chunks {
        let p = docs.join(ch.chunk_ref.object_key.as_str());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &ch.bytes).unwrap();
        shared.confirm_upload(&ch.chunk_ref.object_key);
        rogue_paths.push(p);
    }
    let mp2 = docs.join(managed_gen2.manifest_key.as_str());
    fs::create_dir_all(mp2.parent().unwrap()).unwrap();
    fs::write(&mp2, &managed_gen2.manifest_bytes).unwrap();
    shared.confirm_upload(&managed_gen2.manifest_key);
    rogue_paths.push(mp2);

    // Both `preview_recovery` (fresh library) and `resume_recovery` MUST reject gen 1 draft
    // under gen 2 managed with ZERO PUTs!
    let (_dir_prev_chk, db_prev_chk) = new_db();
    prov.reset_metrics();
    let prev_mixed_same_writer = preview_recovery(
        &db_prev_chk,
        &PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-mid-mix".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        },
        None,
        Some(&prov),
    )
    .unwrap();
    assert!(!prev_mixed_same_writer.can_commit);
    assert!(prev_mixed_same_writer
        .blockers
        .iter()
        .any(|b| matches!(b, RecoveryBlocker::UnsupportedRemoteFormat { .. })));
    assert_eq!(prov.metrics().put_requests, 0);

    prov.reset_metrics();
    let err_c = resume_recovery(
        &db,
        &run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(13_000),
    )
    .unwrap_err();
    assert!(matches!(err_c, RecoveryError::CorruptState(_)), "{err_c:?}");
    assert_eq!(prov.metrics().put_requests, 0);
    assert!(!own_baseline_path.exists());

    // Subcase D: Clear rogue remote files; test altered local `sync_migration_baselines.baseline_json`
    // (1 trailing space appended!) -> MUST refuse BEFORE PUT with ZERO PUTs, then succeed cleanly
    // once exact bytes are restored!
    for p in rogue_paths {
        fs::remove_file(p).unwrap();
    }
    let orig_baseline_json: String = db
        .reader()
        .query_row(
            "SELECT baseline_json FROM sync_migration_baselines WHERE library_id = ?1",
            params![lib.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let altered_baseline_json = format!("{orig_baseline_json} ");
    db.with_tx(|tx| {
        tx.execute(
            "UPDATE sync_migration_baselines SET baseline_json = ?1 WHERE library_id = ?2",
            params![altered_baseline_json, lib.as_str()],
        )?;
        Ok(())
    })
    .unwrap();
    prov.reset_metrics();
    let err_altered = resume_recovery(
        &db,
        &run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(13_500),
    )
    .unwrap_err();
    assert!(
        matches!(err_altered, RecoveryError::CorruptState(_)),
        "{err_altered:?}"
    );
    assert_eq!(prov.metrics().put_requests, 0);
    assert!(!own_baseline_path.exists());

    // Restore exact original bytes -> retry `resume_recovery` stages our own
    // baseline + generation 1; confirming uploads (so our OWN identical baseline is
    // now confirmed under `migrations/`) and resuming reaches `Completed`!
    db.with_tx(|tx| {
        tx.execute(
            "UPDATE sync_migration_baselines SET baseline_json = ?1 WHERE library_id = ?2",
            params![orig_baseline_json, lib.as_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let res_staged = resume_recovery(
        &db,
        &run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(14_000),
    )
    .unwrap();
    assert_eq!(res_staged.final_phase, RecoveryRunPhase::Publishing);
    assert!(own_baseline_path.exists());
    assert!(shared.confirm_all_staged_uploads() > 0);

    let res_done = resume_recovery(
        &db,
        &run_id,
        Some(&mut prov),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(15_000),
    )
    .unwrap();
    assert_eq!(res_done.final_phase, RecoveryRunPhase::Completed);
    assert!(res_done.baseline_confirmed);

    // Subcase F: Exact local staged manifest confirmed while one referenced chunk
    // failed -> `resume_recovery` MUST allow the durable uploader to retry ONLY that
    // missing chunk and confirm generation 1 without minting new history, while an
    // incomplete PEER writer remains blocked with zero PUTs!
    let (_dir_retry, db_retry) = new_db();
    let mut sim_retry = SimulatedProvider::new();
    let lib_retry = LibraryId::parse("lib-chunk-retry").unwrap();
    let dest_retry = DestinationKey::new("sim", "acct-retry", lib_retry.clone()).unwrap();
    let req_retry = PreviewRequest {
        scenario: RecoveryScenario::LegacyMigrateToV2,
        destination: Some(dest_retry.clone()),
        observed_account_id: Some("acct-retry".to_string()),
        protection_mode: ProtectionMode::UnencryptedTestDraft,
        runtime_mode: PublicationRuntimeMode::OfflineSimulator,
        explicit_baseline_selection: None,
    };
    let prev_retry =
        preview_recovery(&db_retry, &req_retry, Some(&legacy_src), Some(&sim_retry)).unwrap();
    assert!(prev_retry.can_commit);
    let rep_retry = commit_recovery(
        &db_retry,
        &RecoveryConfirmation {
            request: req_retry,
            expected_preview_fingerprint: prev_retry.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(15_100),
        },
        Some(&legacy_src),
        Some(&mut sim_retry),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        None,
        None,
    )
    .unwrap();
    assert_eq!(rep_retry.phase, RecoveryRunPhase::Publishing);

    let staged_summary =
        crate::sync::publish::load_staged_generation_summary(&db_retry, &dest_retry)
            .unwrap()
            .unwrap();
    assert_eq!(staged_summary.generation, 1);
    let failed_chunk_key = sim_retry
        .newly_staged_keys()
        .into_iter()
        .find(|k| matches!(k, ObjectKey::Chunk { .. }))
        .expect("staged chunk key");
    sim_retry
        .fail_staged(&failed_chunk_key, "transient chunk drop")
        .unwrap();
    // Confirm the manifest, baseline, blobs, and other chunks — leaving ONLY the
    // failed chunk missing behind our confirmed local staged manifest!
    sim_retry.confirm_all_staged().unwrap();
    assert!(sim_retry.confirmed_keys().contains(&staged_summary.manifest_key));
    assert!(!sim_retry.confirmed_keys().contains(&failed_chunk_key));

    // Inject an unrelated incomplete PEER writer (manifest confirmed, chunk missing)
    // first and confirm `resume_recovery` STILL blocks it with ZERO new PUTs!
    let peer_writer = WriterId::from_uuid(uuid::Uuid::new_v4());
    let peer_gen = encode_writer_generation_with_mode(
        &lib_retry,
        peer_writer,
        1,
        Replica::new(peer_writer, 0, ReplicaState::new())
            .unwrap()
            .state(),
        ProtectionMode::UnencryptedTestDraft,
    )
    .unwrap();
    // Put ONLY the peer manifest (no chunks) and confirm it!
    sim_retry
        .put_immutable(&peer_gen.manifest_key, &peer_gen.manifest_bytes)
        .unwrap();
    sim_retry.confirm_all_staged().unwrap();
    sim_retry.reset_metrics();
    let err_peer = resume_recovery(
        &db_retry,
        &rep_retry.run_id,
        Some(&mut sim_retry),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-retry"),
        Some(15_200),
    )
    .unwrap_err();
    assert!(matches!(err_peer, RecoveryError::CorruptState(_)), "{err_peer:?}");
    assert_eq!(sim_retry.metrics().put_requests, 0);

    // Remove the incomplete peer manifest -> now ONLY our exact in-flight staged
    // manifest is missing a chunk -> `resume_recovery` retries the chunk without
    // creating a new generation, and confirming reaches `Completed`!
    sim_retry.delete(&peer_gen.manifest_key).unwrap();
    let res_retry_1 = resume_recovery(
        &db_retry,
        &rep_retry.run_id,
        Some(&mut sim_retry),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-retry"),
        Some(15_300),
    )
    .unwrap();
    assert_eq!(res_retry_1.final_phase, RecoveryRunPhase::Publishing);
    let still_staged =
        crate::sync::publish::load_staged_generation_summary(&db_retry, &dest_retry)
            .unwrap()
            .unwrap();
    assert_eq!(
        still_staged.generation, 1,
        "chunk retry must reuse exact staged generation 1 without minting new history"
    );
    sim_retry.confirm_all_staged().unwrap();
    let res_retry_done = resume_recovery(
        &db_retry,
        &rep_retry.run_id,
        Some(&mut sim_retry),
        PublicationRuntimeMode::OfflineSimulator,
        Some("acct-retry"),
        Some(15_400),
    )
    .unwrap();
    assert_eq!(res_retry_done.final_phase, RecoveryRunPhase::Completed);
    assert!(res_retry_done.baseline_confirmed);
    assert_eq!(
        crate::sync::publish::load_destination_writer(&db_retry, &dest_retry, staged_summary.writer_id)
            .unwrap()
            .unwrap()
            .last_confirmed_generation,
        1
    );

    // Subcase E: Also verify safe rollback works cleanly after pre-publish refusal!
    let (_dir2, db2) = new_db();
    let mut run_id2 = String::new();
    let mut hook2 = |b: RecoveryBoundary, rid: &str| {
        if b == RecoveryBoundary::AfterDbCommitBeforePublish {
            run_id2 = rid.to_string();
            return Err("interrupt2".to_string());
        }
        Ok(())
    };
    let shared2 = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-mid-mix-2")).unwrap();
    let backend2 = shared2.device_backend(Some(SimulatedAccountToken::new("acct-mid-mix", 2)));
    let mut prov2 = build_m4b_icloud_provider(
        Arc::clone(&backend2),
        &lib,
        "acct-mid-mix",
        2,
        tmp.path().join("stage-mid-mix-2"),
    );
    let prev2 = preview_recovery(&db2, &req, Some(&legacy_src), Some(&prov2)).unwrap();
    let _ = commit_recovery(
        &db2,
        &RecoveryConfirmation {
            request: req,
            expected_preview_fingerprint: prev2.preview_fingerprint,
            decisions: BTreeMap::new(),
            publish_approved: true,
            now_ms: Some(16_000),
        },
        Some(&legacy_src),
        Some(&mut prov2),
        &CancellationToken::new(),
        &DefaultSpaceProvider,
        Some(&mut hook2),
        None,
    )
    .unwrap_err();
    let docs2 = shared2.container_root().join("Documents");
    let draft2_p = docs2.join(draft_baseline.object_key.as_str());
    fs::create_dir_all(draft2_p.parent().unwrap()).unwrap();
    fs::write(&draft2_p, &draft_baseline.bytes).unwrap();
    shared2.confirm_upload(&draft_baseline.object_key);
    assert!(resume_recovery(
        &db2,
        &run_id2,
        Some(&mut prov2),
        PublicationRuntimeMode::Production,
        Some("acct-mid-mix"),
        Some(17_000),
    )
    .is_err());
    assert_eq!(prov2.metrics().put_requests, 0);
    let rb = rollback_recovery_run(&db2, &run_id2).unwrap();
    assert_eq!(rb.removed_new_file_count, 1);
    assert!(load_active_destination(&db2).unwrap().is_none());
}

#[test]
fn m4b_review_finding_4_coord_write_hook_cancellation_halts_publication_durably_with_zero_puts() {
    use std::sync::Arc;

    use crate::sync::icloud::simulated_backend::{
        SharedSimulatedIcloudContainer, SimulatedAccountToken,
    };

    for (label, use_legacy) in [
        ("first_migration_baseline_first", true),
        ("empty_destination_blob_first", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let shared =
            SharedSimulatedIcloudContainer::new(tmp.path().join(format!("icloud-{label}")))
                .unwrap();
        let lib = LibraryId::parse(&format!("lib-cancel-{label}")).unwrap();
        let dest = DestinationKey::new("icloud", "acct-cancel-hook", lib.clone()).unwrap();
        let backend =
            shared.device_backend(Some(SimulatedAccountToken::new("acct-cancel-hook", 1)));
        let mut prov = build_m4b_icloud_provider(
            Arc::clone(&backend),
            &lib,
            "acct-cancel-hook",
            1,
            tmp.path().join("stage-cancel"),
        );

        let (dir, db) = new_db();
        let (legacy_src, _, _) = build_signature_legacy_source();
        if !use_legacy {
            let book_bytes = epub_bytes("cancel-hook-local");
            fs::write(dir.path().join("books/b-cancel.epub"), &book_bytes).unwrap();
            insert_book_row(
                &db,
                "b-cancel",
                "Cancel Book",
                "Author",
                "books/b-cancel.epub",
                "epub",
                "reading",
                15,
                None,
                1_000,
                2_000,
                "dev-c",
                None,
                None,
            );
        }

        let req = PreviewRequest {
            scenario: if use_legacy {
                RecoveryScenario::LegacyMigrateToV2
            } else {
                RecoveryScenario::EmptyDestination
            },
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-cancel-hook".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(
            &db,
            &req,
            use_legacy.then_some(&legacy_src as &dyn LegacySource),
            Some(&prov),
        )
        .unwrap();
        assert!(prev.can_commit, "{label} blockers: {:?}", prev.blockers);

        let container_before = dir_tree_sha256(shared.container_root());
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        // Cancel the recovery token immediately before the FIRST coordinated
        // write accessor executes inside `IcloudProvider`!
        backend.set_coord_write_hook(Some(Arc::new(move |_path| {
            cancel_clone.cancel();
            None
        })));
        prov.reset_metrics();

        let err = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(10_000),
            },
            use_legacy.then_some(&legacy_src as &dyn LegacySource),
            Some(&mut prov),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, RecoveryError::Cancelled { .. }),
            "{label}: expected Cancelled, got {err:?}"
        );
        assert_eq!(
            prov.metrics().put_requests,
            0,
            "{label}: cancellation before placement must perform ZERO PUTs"
        );
        assert_eq!(
            dir_tree_sha256(shared.container_root()),
            container_before,
            "{label}: container must have ZERO files placed"
        );

        let run_id = load_recovery_runs(&db)
            .unwrap()
            .first()
            .unwrap()
            .run_id
            .clone();
        drop(db);

        // Reopen DB from disk (restart) and clear the hook so ONLY durable state
        // prevents continued publication!
        backend.set_coord_write_hook(None);
        let reopened = Db::init(dir.path()).unwrap();
        assert!(
            load_active_destination(&reopened).unwrap().is_none(),
            "{label}: binding must be inactive after reopen"
        );
        let dest_rec = crate::sync::publish::load_destination(&reopened, &dest)
            .unwrap()
            .unwrap();
        assert!(!dest_rec.is_active, "{label}");
        assert_eq!(
            dest_rec.status,
            crate::sync::publish::DestinationStatus::Disconnected,
            "{label}"
        );

        let run_rec = load_recovery_runs(&reopened)
            .unwrap()
            .into_iter()
            .find(|r| r.run_id == run_id)
            .unwrap();
        assert_eq!(run_rec.phase, RecoveryRunPhase::Cancelled, "{label}");

        // Restarting / resuming MUST stay Cancelled with ZERO PUTs!
        prov.reset_metrics();
        let res = resume_recovery(
            &reopened,
            &run_id,
            Some(&mut prov),
            PublicationRuntimeMode::Production,
            Some("acct-cancel-hook"),
            Some(12_000),
        )
        .unwrap();
        assert_eq!(res.final_phase, RecoveryRunPhase::Cancelled, "{label}");
        assert_eq!(prov.metrics().put_requests, 0, "{label}");

        // Stale ordinary `publish_cycle` must fail closed (`StaleBinding`) with ZERO PUTs!
        let stale_tok = BindingToken {
            destination: dest.clone(),
            binding_epoch: dest_rec.binding_epoch,
        };
        assert!(publish_cycle(
            &reopened,
            &stale_tok,
            PublicationRuntimeMode::Production,
            &mut prov
        )
        .is_err());
        assert_eq!(prov.metrics().put_requests, 0, "{label}");
        assert_eq!(dir_tree_sha256(shared.container_root()), container_before);

        // Clean rollback AFTER reopen MUST succeed on BOTH baseline-first AND
        // blob-first `EmptyDestination` (even though `stage_or_resume_local`
        // wrote publication-owned `sync_*` rows before the first blob hook fired)!
        let rb = rollback_recovery_run(&reopened, &run_id).unwrap();
        assert_eq!(
            rb.removed_new_file_count,
            usize::from(use_legacy),
            "{label}: unexpected removed_new_file_count"
        );
        assert!(
            load_active_destination(&reopened).unwrap().is_none(),
            "{label}"
        );
        assert!(
            crate::sync::publish::load_staged_generation_summary(&reopened, &dest)
                .unwrap()
                .is_none(),
            "{label}: rollback must restore pre-staging DB cleanly"
        );
    }

    // Competing standalone MCP DB edit or file edit after cancelled EmptyDestination
    // MUST still reject rollback as stale while retaining the verified backup!
    for mutate_file in [false, true] {
        let tmp = TempDir::new().unwrap();
        let shared = SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-stale")).unwrap();
        let lib = LibraryId::parse("lib-cancel-stale").unwrap();
        let dest = DestinationKey::new("icloud", "acct-cancel-stale", lib.clone()).unwrap();
        let backend =
            shared.device_backend(Some(SimulatedAccountToken::new("acct-cancel-stale", 1)));
        let mut prov = build_m4b_icloud_provider(
            Arc::clone(&backend),
            &lib,
            "acct-cancel-stale",
            1,
            tmp.path().join("stage-stale"),
        );
        let (dir, db) = new_db();
        let book_bytes = epub_bytes("cancel-stale-book");
        fs::write(dir.path().join("books/b-stale.epub"), &book_bytes).unwrap();
        insert_book_row(
            &db,
            "b-stale",
            "Original Title",
            "Author",
            "books/b-stale.epub",
            "epub",
            "reading",
            15,
            None,
            1_000,
            2_000,
            "dev-c",
            None,
            None,
        );
        let req = PreviewRequest {
            scenario: RecoveryScenario::EmptyDestination,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-cancel-stale".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db, &req, None, Some(&prov)).unwrap();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        backend.set_coord_write_hook(Some(Arc::new(move |_path| {
            cancel_clone.cancel();
            None
        })));
        let err = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(20_000),
            },
            None,
            Some(&mut prov),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::Cancelled { .. }));
        assert_eq!(prov.metrics().put_requests, 0);
        let run_rec = load_recovery_runs(&db).unwrap().into_iter().next().unwrap();
        drop(db);

        backend.set_coord_write_hook(None);
        let reopened = Db::init(dir.path()).unwrap();
        if mutate_file {
            fs::write(dir.path().join("books/b-stale.epub"), epub_bytes("newer-file-edit")).unwrap();
        } else {
            let mcp_conn = Connection::open(dir.path().join("quill.db")).unwrap();
            mcp_conn
                .execute(
                    "UPDATE books SET title = 'MCP Competing Title', updated_at = 25000 WHERE id = 'b-stale'",
                    [],
                )
                .unwrap();
        }
        let rb_err = rollback_recovery_run(&reopened, &run_rec.run_id).unwrap_err();
        assert!(
            matches!(rb_err, RecoveryError::RollbackRejectedStale { .. }),
            "mutate_file={mutate_file}: expected RollbackRejectedStale, got {rb_err:?}"
        );
        assert!(dir
            .path()
            .join(run_rec.rollback_rel_dir.as_ref().unwrap())
            .join("manifest.json")
            .exists());
    }

    // M4b sign-out pause (bumping binding_epoch) inside the first coordinated
    // write hook followed by recovery cancel MUST persist `Cancelled`, send
    // zero PUTs, keep the newer paused epoch intact, and refuse rollback as
    // stale without absorbing the pause!
    {
        let tmp = TempDir::new().unwrap();
        let shared =
            SharedSimulatedIcloudContainer::new(tmp.path().join("icloud-pause-hook")).unwrap();
        let lib = LibraryId::parse("lib-cancel-m4b-pause").unwrap();
        let dest = DestinationKey::new("icloud", "acct-cancel-pause", lib.clone()).unwrap();
        let backend =
            shared.device_backend(Some(SimulatedAccountToken::new("acct-cancel-pause", 1)));
        let mut prov = build_m4b_icloud_provider(
            Arc::clone(&backend),
            &lib,
            "acct-cancel-pause",
            1,
            tmp.path().join("stage-pause-hook"),
        );
        let (dir, db) = new_db();
        let book_bytes = epub_bytes("cancel-pause-book");
        fs::write(dir.path().join("books/b-pause.epub"), &book_bytes).unwrap();
        insert_book_row(
            &db,
            "b-pause",
            "Pause Hook Book",
            "Author",
            "books/b-pause.epub",
            "epub",
            "reading",
            15,
            None,
            1_000,
            2_000,
            "dev-p",
            None,
            None,
        );
        let req = PreviewRequest {
            scenario: RecoveryScenario::EmptyDestination,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-cancel-pause".to_string()),
            protection_mode: ProtectionMode::ProviderManaged,
            runtime_mode: PublicationRuntimeMode::Production,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery(&db, &req, None, Some(&prov)).unwrap();
        let container_before = dir_tree_sha256(shared.container_root());

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let db_for_hook = db.clone();
        let dest_for_hook = dest.clone();
        backend.set_coord_write_hook(Some(Arc::new(move |_path| {
            // Simulate M4b pausing the active binding on sign-out (bumping binding_epoch),
            // then cancelling recovery right before placement!
            let active = load_active_destination(&db_for_hook).unwrap().unwrap();
            let tok = BindingToken {
                destination: dest_for_hook.clone(),
                binding_epoch: active.binding_epoch,
            };
            let _ = crate::sync::publish::pause_binding_for_account_change(
                &db_for_hook,
                &tok,
                None,
            )
            .unwrap();
            cancel_clone.cancel();
            None
        })));
        prov.reset_metrics();

        let err = commit_recovery(
            &db,
            &RecoveryConfirmation {
                request: req,
                expected_preview_fingerprint: prev.preview_fingerprint,
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(30_000),
            },
            None,
            Some(&mut prov),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, RecoveryError::Cancelled { .. }), "{err:?}");
        assert_eq!(prov.metrics().put_requests, 0);
        assert_eq!(dir_tree_sha256(shared.container_root()), container_before);

        let run_rec = load_recovery_runs(&db).unwrap().into_iter().next().unwrap();
        assert_eq!(run_rec.phase, RecoveryRunPhase::Cancelled);
        drop(db);

        backend.set_coord_write_hook(None);
        let reopened = Db::init(dir.path()).unwrap();
        let paused_dest = crate::sync::publish::load_destination(&reopened, &dest)
            .unwrap()
            .unwrap();
        assert!(!paused_dest.is_active);
        assert_eq!(
            paused_dest.status,
            crate::sync::publish::DestinationStatus::PausedAccountMismatch
        );
        assert_eq!(paused_dest.binding_epoch, 2);

        let rb_err = rollback_recovery_run(&reopened, &run_rec.run_id).unwrap_err();
        assert!(
            matches!(rb_err, RecoveryError::RollbackRejectedStale { .. }),
            "rollback must NOT absorb or erase M4b's newer paused epoch: {rb_err:?}"
        );
        assert!(dir
            .path()
            .join(run_rec.rollback_rel_dir.as_ref().unwrap())
            .join("manifest.json")
            .exists());
        let still_paused = crate::sync::publish::load_destination(&reopened, &dest)
            .unwrap()
            .unwrap();
        assert_eq!(
            still_paused.status,
            crate::sync::publish::DestinationStatus::PausedAccountMismatch
        );
        assert_eq!(still_paused.binding_epoch, 2);
    }
}
