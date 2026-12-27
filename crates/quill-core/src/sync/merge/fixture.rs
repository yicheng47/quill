use std::collections::BTreeMap;

use rusqlite::params;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::db::Db;

use super::{
    AuthoringPair, MergeResult, ReadingPosition, ReadingStatus, Replica, ReplicaProjection,
    ReplicaState, WriterId,
};

pub const FIXTURE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaSpec {
    pub writer_id: WriterId,
    pub starting_counter: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FixtureEdit {
    MarkFinished {
        replica: String,
        book_id: String,
    },
    MarkUnread {
        replica: String,
        book_id: String,
    },
    MarkReading {
        replica: String,
        book_id: String,
    },
    OpenBook {
        replica: String,
        book_id: String,
    },
    CloseBook {
        replica: String,
        book_id: String,
    },
    RelocateReadingState {
        replica: String,
        book_id: String,
        progress: u8,
        locator: Option<String>,
    },
    RereadReadingState {
        replica: String,
        book_id: String,
        progress: u8,
        locator: Option<String>,
    },
    ResolveReadingState {
        replica: String,
        book_id: String,
        status: ReadingStatus,
        progress: u8,
        locator: Option<String>,
        shown_authors: Vec<AuthoringPair>,
    },
    SetHighlightColor {
        replica: String,
        highlight_id: String,
        color: String,
    },
    SetHighlightNote {
        replica: String,
        highlight_id: String,
        note: Option<String>,
    },
    ResolveHighlightNote {
        replica: String,
        highlight_id: String,
        note: Option<String>,
        shown_authors: Vec<AuthoringPair>,
    },
    SyncPair {
        from: String,
        to: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureExpected {
    pub replica_counters: BTreeMap<String, u64>,
    pub state: ReplicaState,
    pub projected: ReplicaProjection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeFixture {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub replicas: BTreeMap<String, ReplicaSpec>,
    pub initial_state: ReplicaState,
    pub edits: Vec<FixtureEdit>,
    pub delivery_orders: Vec<Vec<String>>,
    pub expected: FixtureExpected,
}

pub fn load_fixture(json: &str) -> MergeFixture {
    let fixture: MergeFixture =
        serde_json::from_str(json).expect("fixture JSON should deserialize cleanly");
    assert_eq!(
        fixture.schema_version, FIXTURE_SCHEMA_VERSION,
        "fixture {} has unsupported schema_version {}",
        fixture.id, fixture.schema_version
    );
    fixture
}

fn apply_edit(replicas: &mut BTreeMap<String, Replica>, edit: &FixtureEdit) -> MergeResult<()> {
    match edit {
        FixtureEdit::MarkFinished { replica, book_id } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .mark_finished(book_id)?;
        }
        FixtureEdit::MarkUnread { replica, book_id } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .mark_unread(book_id)?;
        }
        FixtureEdit::MarkReading { replica, book_id } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .mark_reading(book_id)?;
        }
        FixtureEdit::OpenBook { replica, book_id } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .open_book(book_id)?;
        }
        FixtureEdit::CloseBook { replica, book_id } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .close_book(book_id);
        }
        FixtureEdit::RelocateReadingState {
            replica,
            book_id,
            progress,
            locator,
        } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .relocate_reading_state(book_id, *progress, locator.clone())?;
        }
        FixtureEdit::RereadReadingState {
            replica,
            book_id,
            progress,
            locator,
        } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .reread_reading_state(book_id, *progress, locator.clone())?;
        }
        FixtureEdit::ResolveReadingState {
            replica,
            book_id,
            status,
            progress,
            locator,
            shown_authors,
        } => {
            let pos = ReadingPosition::new(*status, *progress, locator.clone())?;
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .resolve_reading_state(book_id, pos, shown_authors)?;
        }
        FixtureEdit::SetHighlightColor {
            replica,
            highlight_id,
            color,
        } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .set_highlight_color(highlight_id, color.clone())?;
        }
        FixtureEdit::SetHighlightNote {
            replica,
            highlight_id,
            note,
        } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .set_highlight_note(highlight_id, note.clone())?;
        }
        FixtureEdit::ResolveHighlightNote {
            replica,
            highlight_id,
            note,
            shown_authors,
        } => {
            replicas
                .get_mut(replica)
                .unwrap_or_else(|| panic!("unknown replica {replica}"))
                .resolve_highlight_note(highlight_id, note.clone(), shown_authors)?;
        }
        FixtureEdit::SyncPair { from, to } => {
            let snapshot = replicas
                .get(from)
                .unwrap_or_else(|| panic!("unknown source replica {from}"))
                .state()
                .clone();
            replicas
                .get_mut(to)
                .unwrap_or_else(|| panic!("unknown target replica {to}"))
                .merge_from(&snapshot)?;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedBookRow {
    status: String,
    progress: i32,
    locator: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedHighlightRow {
    color: String,
    note: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct SqliteProjectionSnapshot {
    books: BTreeMap<String, ProjectedBookRow>,
    highlights: BTreeMap<String, ProjectedHighlightRow>,
}

/// Seed synthetic rows for every book and highlight referenced by `state` into
/// a temporary SQLite library, project the converged values, and return the
/// projected rows read back via SQLite.
fn project_into_temp_sqlite(
    state: &ReplicaState,
    projection: &ReplicaProjection,
) -> SqliteProjectionSnapshot {
    let dir = TempDir::new().expect("temp dir");
    let db = Db::init(dir.path()).expect("init temp sqlite db");

    db.with_tx(|tx| {
        let mut book_ids: std::collections::BTreeSet<&str> =
            state.reading_states.keys().map(String::as_str).collect();
        for highlight in state.highlights.values() {
            book_ids.insert(highlight.book_id.as_str());
        }

        for book_id in book_ids {
            tx.execute(
                "INSERT INTO books (id, title, author, file_path, format, status, progress, current_cfi, created_at, updated_at)
                 VALUES (?1, 'Synthetic Book', 'Synthetic Author', 'books/synthetic.epub', 'epub', 'unread', 0, NULL, 1000, 1000)",
                params![book_id],
            )?;
        }

        for highlight in state.highlights.values() {
            tx.execute(
                "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'yellow', NULL, ?4, 1000, 1000)",
                params![
                    highlight.id,
                    highlight.book_id,
                    highlight.cfi_range,
                    highlight.text_content
                ],
            )?;
        }

        for (book_id, rs) in &projection.reading_states {
            if let Some(pos) = &rs.projected {
                tx.execute(
                    "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3 WHERE id = ?4",
                    params![pos.status.as_str(), i32::from(pos.progress), pos.locator, book_id],
                )?;
            }
        }

        for (highlight_id, hl) in &projection.highlights {
            let color = hl.color.as_deref().unwrap_or("yellow");
            tx.execute(
                "UPDATE highlights SET color = ?1, note = ?2 WHERE id = ?3",
                params![color, hl.note, highlight_id],
            )?;
        }

        Ok(())
    })
    .expect("project into temp sqlite");

    let conn = db.reader();

    let mut books = BTreeMap::new();
    for book_id in projection.reading_states.keys() {
        let row = conn
            .query_row(
                "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
                params![book_id],
                |r| {
                    Ok(ProjectedBookRow {
                        status: r.get(0)?,
                        progress: r.get(1)?,
                        locator: r.get(2)?,
                    })
                },
            )
            .expect("query projected book row");
        books.insert(book_id.clone(), row);
    }

    let mut highlights = BTreeMap::new();
    for highlight_id in projection.highlights.keys() {
        let row = conn
            .query_row(
                "SELECT color, note FROM highlights WHERE id = ?1",
                params![highlight_id],
                |r| {
                    Ok(ProjectedHighlightRow {
                        color: r.get(0)?,
                        note: r.get(1)?,
                    })
                },
            )
            .expect("query projected highlight row");
        highlights.insert(highlight_id.clone(), row);
    }

    SqliteProjectionSnapshot { books, highlights }
}

/// Verify that initial fixture histories remain strictly field-specific:
/// every initial authoring pair belongs to at most one field, no field's
/// `supersedes` vector references an authoring pair assigned to a different
/// field, and each replica's `starting_counter` is at least the highest
/// counter already used by its writer in `initial_state`.
fn assert_field_specific_initial_history(
    fixture_id: &str,
    replicas: &BTreeMap<String, ReplicaSpec>,
    initial_state: &ReplicaState,
) {
    let mut owners: BTreeMap<AuthoringPair, String> = BTreeMap::new();
    let mut field_supersedes: Vec<(String, Vec<(WriterId, u64)>)> = Vec::new();
    let mut max_writer_counter: BTreeMap<WriterId, u64> = BTreeMap::new();

    let mut record_field = |field_key: String, authors: Vec<AuthoringPair>, sups: Vec<(WriterId, u64)>| {
        for pair in authors {
            if let Some(prev) = owners.insert(pair, field_key.clone()) {
                panic!(
                    "fixture {fixture_id} assigns authoring pair {pair} to both {prev} and {field_key}"
                );
            }
            let slot = max_writer_counter.entry(pair.writer).or_insert(0);
            *slot = (*slot).max(pair.counter);
        }
        for &(writer, counter) in &sups {
            let slot = max_writer_counter.entry(writer).or_insert(0);
            *slot = (*slot).max(counter);
        }
        field_supersedes.push((field_key, sups));
    };

    for (book_id, rs) in &initial_state.reading_states {
        let authors = rs.position.candidates().iter().map(|c| c.author).collect();
        let sups = rs
            .position
            .candidates()
            .iter()
            .flat_map(|c| c.supersedes.entries().iter().map(|(&w, &n)| (w, n)))
            .collect();
        record_field(format!("reading_state:{book_id}"), authors, sups);
    }

    for (hl_id, hl) in &initial_state.highlights {
        let color_authors = hl.color.candidates().iter().map(|c| c.author).collect();
        let color_sups = hl
            .color
            .candidates()
            .iter()
            .flat_map(|c| c.supersedes.entries().iter().map(|(&w, &n)| (w, n)))
            .collect();
        record_field(format!("highlight:{hl_id}:color"), color_authors, color_sups);

        let note_authors = hl.note.candidates().iter().map(|c| c.author).collect();
        let note_sups = hl
            .note
            .candidates()
            .iter()
            .flat_map(|c| c.supersedes.entries().iter().map(|(&w, &n)| (w, n)))
            .collect();
        record_field(format!("highlight:{hl_id}:note"), note_authors, note_sups);
    }

    for (field_key, sups) in field_supersedes {
        for (writer, counter) in sups {
            let pair = AuthoringPair::new(writer, counter).expect("normalized non-zero counter");
            if let Some(owner) = owners.get(&pair) {
                assert_eq!(
                    owner, &field_key,
                    "fixture {fixture_id} initial history for {field_key} references {pair}, which belongs to {owner}"
                );
            }
        }
    }

    for (name, spec) in replicas {
        if let Some(&used_max) = max_writer_counter.get(&spec.writer_id) {
            assert!(
                spec.starting_counter >= used_max,
                "fixture {fixture_id} replica {name} starting_counter {} is below initial counter {used_max}",
                spec.starting_counter
            );
        }
    }
}

/// Execute a versioned M2a fixture across all declared delivery orders,
/// reversed orders, duplicate deliveries, repeated passes, pairwise replica
/// convergence, and temporary SQLite library projections.
pub fn verify_fixture(fixture: &MergeFixture) {
    assert_eq!(
        fixture.schema_version, FIXTURE_SCHEMA_VERSION,
        "fixture {} schema version mismatch",
        fixture.id
    );
    assert!(
        !fixture.delivery_orders.is_empty(),
        "fixture {} must define at least one delivery order",
        fixture.id
    );

    let mut normalized_initial = fixture.initial_state.clone();
    normalized_initial
        .normalize()
        .expect("initial_state must be valid");
    assert_eq!(
        fixture.initial_state, normalized_initial,
        "fixture {} initial_state should already be normalized",
        fixture.id
    );
    assert_field_specific_initial_history(&fixture.id, &fixture.replicas, &fixture.initial_state);

    let mut normalized_expected = fixture.expected.state.clone();
    normalized_expected
        .normalize()
        .expect("expected.state must be valid");
    assert_eq!(
        fixture.expected.state, normalized_expected,
        "fixture {} expected.state should already be normalized",
        fixture.id
    );
    assert_eq!(
        fixture.expected.state.project(),
        fixture.expected.projected,
        "fixture {} expected.projected must match expected.state.project()",
        fixture.id
    );

    let mut replicas: BTreeMap<String, Replica> = fixture
        .replicas
        .iter()
        .map(|(name, spec)| {
            let replica = Replica::new(
                spec.writer_id,
                spec.starting_counter,
                fixture.initial_state.clone(),
            )
            .expect("create replica");
            (name.clone(), replica)
        })
        .collect();

    for edit in &fixture.edits {
        apply_edit(&mut replicas, edit).unwrap_or_else(|err| {
            panic!("fixture {} edit {:?} failed: {err}", fixture.id, edit)
        });
    }

    let actual_counters: BTreeMap<String, u64> = replicas
        .iter()
        .map(|(name, replica)| (name.clone(), replica.counter()))
        .collect();
    assert_eq!(
        actual_counters, fixture.expected.replica_counters,
        "fixture {} replica counters mismatch",
        fixture.id
    );

    let expected_state_json =
        serde_json::to_value(&fixture.expected.state).expect("serialize expected state");
    let expected_projected_json =
        serde_json::to_value(&fixture.expected.projected).expect("serialize expected projection");

    let expected_sqlite = SqliteProjectionSnapshot {
        books: fixture
            .expected
            .projected
            .reading_states
            .iter()
            .filter_map(|(book_id, rs)| {
                rs.projected.as_ref().map(|pos| {
                    (
                        book_id.clone(),
                        ProjectedBookRow {
                            status: pos.status.as_str().to_string(),
                            progress: i32::from(pos.progress),
                            locator: pos.locator.clone(),
                        },
                    )
                })
            })
            .collect(),
        highlights: fixture
            .expected
            .projected
            .highlights
            .iter()
            .map(|(hl_id, hl)| {
                (
                    hl_id.clone(),
                    ProjectedHighlightRow {
                        color: hl.color.clone().unwrap_or_else(|| "yellow".to_string()),
                        note: hl.note.clone(),
                    },
                )
            })
            .collect(),
    };

    for order in &fixture.delivery_orders {
        // 1. Fresh temporary receiver applying this delivery order.
        let mut receiver = fixture.initial_state.clone();
        for name in order {
            let incoming = replicas
                .get(name)
                .unwrap_or_else(|| panic!("fixture {} unknown delivery replica {name}", fixture.id))
                .state();
            receiver.merge_into(incoming).expect("merge delivery");
        }

        assert_eq!(
            receiver, fixture.expected.state,
            "fixture {} state mismatch for delivery order {:?}",
            fixture.id, order
        );
        assert_eq!(
            serde_json::to_value(&receiver).expect("serialize receiver"),
            expected_state_json,
            "fixture {} normalized JSON mismatch for delivery order {:?}",
            fixture.id, order
        );
        let projected = receiver.project();
        assert_eq!(
            projected, fixture.expected.projected,
            "fixture {} projection mismatch for delivery order {:?}",
            fixture.id, order
        );
        assert_eq!(
            serde_json::to_value(&projected).expect("serialize projection"),
            expected_projected_json,
            "fixture {} projected JSON mismatch for delivery order {:?}",
            fixture.id, order
        );

        // 2. Second pass in both forward and reversed order must make no changes.
        for name in order {
            let incoming = replicas[name].state();
            let changed = receiver.merge_into(incoming).expect("repeat merge");
            assert!(
                !changed,
                "fixture {} second pass unexpectedly changed state for {name} in order {:?}",
                fixture.id, order
            );
        }
        for name in order.iter().rev() {
            let incoming = replicas[name].state();
            let changed = receiver.merge_into(incoming).expect("reverse repeat merge");
            assert!(
                !changed,
                "fixture {} reversed second pass unexpectedly changed state for {name}",
                fixture.id
            );
        }
        assert_eq!(receiver, fixture.expected.state);

        // 3. Duplicate-input delivery (every source delivered twice, then reversed).
        let mut dup_receiver = fixture.initial_state.clone();
        for name in order {
            let incoming = replicas[name].state();
            dup_receiver.merge_into(incoming).expect("first delivery");
            let dup_changed = dup_receiver
                .merge_into(incoming)
                .expect("duplicate delivery");
            assert!(
                !dup_changed,
                "fixture {} immediate duplicate of {name} unexpectedly changed state",
                fixture.id
            );
        }
        for name in order.iter().rev() {
            let incoming = replicas[name].state();
            let dup_changed = dup_receiver
                .merge_into(incoming)
                .expect("reversed duplicate delivery");
            assert!(
                !dup_changed,
                "fixture {} trailing reversed duplicate of {name} unexpectedly changed state",
                fixture.id
            );
        }
        assert_eq!(dup_receiver, fixture.expected.state);
        assert_eq!(dup_receiver.project(), fixture.expected.projected);

        // 4. Temporary SQLite projection convergence across delivery orders.
        let sqlite_rows = project_into_temp_sqlite(&receiver, &projected);
        assert_eq!(
            sqlite_rows, expected_sqlite,
            "fixture {} SQLite projection mismatch for delivery order {:?}",
            fixture.id, order
        );
    }

    // 5. Participating replicas converging with each other from unmodified
    //    pre-sync snapshots in both forward and reverse order must all reach
    //    identical expected state, and a second full sync pass must be a no-op.
    let names: Vec<String> = replicas.keys().cloned().collect();
    for reverse in [false, true] {
        let mut peers = replicas.clone();
        let peer_order: Vec<String> = if reverse {
            names.iter().rev().cloned().collect()
        } else {
            names.clone()
        };

        for target in &names {
            for source in &peer_order {
                if source == target {
                    continue;
                }
                let incoming = replicas[source].state();
                peers
                    .get_mut(target)
                    .unwrap()
                    .merge_from(incoming)
                    .expect("peer merge");
            }
        }

        for (name, peer) in &peers {
            assert_eq!(
                peer.state(),
                &fixture.expected.state,
                "fixture {} peer {name} failed to converge (reverse={reverse})",
                fixture.id
            );
            assert_eq!(
                peer.project(),
                fixture.expected.projected,
                "fixture {} peer {name} projection failed to converge (reverse={reverse})",
                fixture.id
            );
        }

        for target in &names {
            for source in &peer_order {
                let incoming = peers[source].state().clone();
                let changed = peers
                    .get_mut(target)
                    .unwrap()
                    .merge_from(&incoming)
                    .expect("second pass peer merge");
                assert!(
                    !changed,
                    "fixture {} second full pass changed peer {target} from {source}",
                    fixture.id
                );
            }
        }
    }
}
