use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::fixture::{load_fixture, verify_fixture};
use super::*;

const FIXTURE_FILES: &[(&str, &str)] = &[
    (
        "01_mark_finished_preserves_locator.json",
        include_str!("../fixtures/m2a/01_mark_finished_preserves_locator.json"),
    ),
    (
        "02_finished_vs_offline_page_turn.json",
        include_str!("../fixtures/m2a/02_finished_vs_offline_page_turn.json"),
    ),
    (
        "03_divergent_session_advance_and_resolve.json",
        include_str!("../fixtures/m2a/03_divergent_session_advance_and_resolve.json"),
    ),
    (
        "04_intentional_reread_moves_backwards.json",
        include_str!("../fixtures/m2a/04_intentional_reread_moves_backwards.json"),
    ),
    (
        "05_mark_unread_and_reopen.json",
        include_str!("../fixtures/m2a/05_mark_unread_and_reopen.json"),
    ),
    (
        "06_unchanged_position_and_finished_reopen_noop.json",
        include_str!("../fixtures/m2a/06_unchanged_position_and_finished_reopen_noop.json"),
    ),
    (
        "07_highlight_note_vs_color.json",
        include_str!("../fixtures/m2a/07_highlight_note_vs_color.json"),
    ),
    (
        "08_highlight_concurrent_distinct_notes_and_resolution.json",
        include_str!("../fixtures/m2a/08_highlight_concurrent_distinct_notes_and_resolution.json"),
    ),
    (
        "09_highlight_equal_concurrent_notes.json",
        include_str!("../fixtures/m2a/09_highlight_equal_concurrent_notes.json"),
    ),
    (
        "10_highlight_late_unseen_edit_survives_resolution.json",
        include_str!("../fixtures/m2a/10_highlight_late_unseen_edit_survives_resolution.json"),
    ),
    (
        "11_tied_scalar_and_three_writer_convergence.json",
        include_str!("../fixtures/m2a/11_tied_scalar_and_three_writer_convergence.json"),
    ),
    (
        "12_concurrent_reading_progress_and_pdf_locator.json",
        include_str!("../fixtures/m2a/12_concurrent_reading_progress_and_pdf_locator.json"),
    ),
    (
        "13_open_session_turn_after_remote_finished.json",
        include_str!("../fixtures/m2a/13_open_session_turn_after_remote_finished.json"),
    ),
    (
        "14_reading_state_late_unseen_edit_survives_resolution.json",
        include_str!("../fixtures/m2a/14_reading_state_late_unseen_edit_survives_resolution.json"),
    ),
];

fn run_named_fixture(file_name: &str) {
    let (_, raw) = FIXTURE_FILES
        .iter()
        .find(|(name, _)| *name == file_name)
        .unwrap_or_else(|| panic!("fixture {file_name} not registered"));
    let fixture = load_fixture(raw);
    verify_fixture(&fixture);
}

#[test]
fn fixture_01_mark_finished_preserves_locator() {
    run_named_fixture("01_mark_finished_preserves_locator.json");
}

#[test]
fn fixture_02_finished_vs_offline_page_turn() {
    run_named_fixture("02_finished_vs_offline_page_turn.json");
}

#[test]
fn fixture_03_divergent_session_advance_and_resolve() {
    run_named_fixture("03_divergent_session_advance_and_resolve.json");
}

#[test]
fn fixture_04_intentional_reread_moves_backwards() {
    run_named_fixture("04_intentional_reread_moves_backwards.json");
}

#[test]
fn fixture_05_mark_unread_and_reopen() {
    run_named_fixture("05_mark_unread_and_reopen.json");
}

#[test]
fn fixture_06_unchanged_position_and_finished_reopen_noop() {
    run_named_fixture("06_unchanged_position_and_finished_reopen_noop.json");
}

#[test]
fn fixture_07_highlight_note_vs_color() {
    run_named_fixture("07_highlight_note_vs_color.json");
}

#[test]
fn fixture_08_highlight_concurrent_distinct_notes_and_resolution() {
    run_named_fixture("08_highlight_concurrent_distinct_notes_and_resolution.json");
}

#[test]
fn fixture_09_highlight_equal_concurrent_notes() {
    run_named_fixture("09_highlight_equal_concurrent_notes.json");
}

#[test]
fn fixture_10_highlight_late_unseen_edit_survives_resolution() {
    run_named_fixture("10_highlight_late_unseen_edit_survives_resolution.json");
}

#[test]
fn fixture_11_tied_scalar_and_three_writer_convergence() {
    run_named_fixture("11_tied_scalar_and_three_writer_convergence.json");
}

#[test]
fn fixture_12_concurrent_reading_progress_and_pdf_locator() {
    run_named_fixture("12_concurrent_reading_progress_and_pdf_locator.json");
}

#[test]
fn fixture_13_open_session_turn_after_remote_finished() {
    run_named_fixture("13_open_session_turn_after_remote_finished.json");
}

#[test]
fn fixture_14_reading_state_late_unseen_edit_survives_resolution() {
    run_named_fixture("14_reading_state_late_unseen_edit_survives_resolution.json");
}

#[test]
fn fixture_directory_has_no_untested_files() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sync/fixtures/m2a");
    let on_disk: BTreeSet<String> = std::fs::read_dir(&dir)
        .expect("read fixtures/m2a directory")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".json"))
        .collect();
    let registered: BTreeSet<String> = FIXTURE_FILES
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    assert_eq!(on_disk, registered);
}

fn make_single_book_and_highlight_initial(w_a: WriterId) -> ReplicaState {
    let mut initial = ReplicaState::new();
    initial.reading_states.insert(
        "b1".to_string(),
        ReadingStateRecord::new(
            "b1",
            FieldRegister::from_candidate(
                FieldCandidate::new(
                    ReadingPosition::new(
                        ReadingStatus::Reading,
                        42,
                        Some("epubcfi(/6/14!/4/2/1:0)".to_string()),
                    )
                    .unwrap(),
                    AuthoringPair::new(w_a, 1).unwrap(),
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
        )
        .unwrap(),
    );
    initial.highlights.insert(
        "h1".to_string(),
        HighlightRecord {
            id: "h1".to_string(),
            book_id: "b1".to_string(),
            cfi_range: "epubcfi(/6/14!/4/2/1:0,/4/2/1:10)".to_string(),
            text_content: Some("Quote".to_string()),
            color: FieldRegister::from_candidate(
                FieldCandidate::new(
                    "yellow".to_string(),
                    AuthoringPair::new(w_a, 2).unwrap(),
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
            note: FieldRegister::from_candidate(
                FieldCandidate::new(
                    Some("Original".to_string()),
                    AuthoringPair::new(w_a, 3).unwrap(),
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
        },
    );
    initial
}

#[test]
fn writer_id_and_authoring_pair_tie_break_ordering() {
    let low = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let mid = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let high = WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap();
    let upper = WriterId::parse("80000000-0000-4000-8000-000000000003".to_uppercase().as_str())
        .unwrap();

    // Unsigned UUID byte ordering: 0x10 < 0x7f < 0x80 (not signed Int8).
    assert!(low < mid);
    assert!(mid < high);
    assert_eq!(high, upper);
    assert_eq!(
        serde_json::to_string(&upper).unwrap(),
        "\"80000000-0000-4000-8000-000000000003\""
    );

    // UUID bytes take precedence over numeric counter.
    let high_small_counter = AuthoringPair::new(high, 1).unwrap();
    let mid_large_counter = AuthoringPair::new(mid, 999).unwrap();
    assert!(high_small_counter > mid_large_counter);

    // Same writer compares counter numerically (10 > 2, not lexicographically).
    let same_2 = AuthoringPair::new(low, 2).unwrap();
    let same_10 = AuthoringPair::new(low, 10).unwrap();
    assert!(same_10 > same_2);
}

#[test]
fn equal_concurrent_notes_preserve_both_histories_for_partial_and_full_followups() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let w_c = WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap();

    let init_pair = AuthoringPair::new(w_a, 1).unwrap();
    let initial = FieldRegister::from_candidate(
        FieldCandidate::new(Some("Old".to_string()), init_pair, VersionVector::new()).unwrap(),
    )
    .unwrap();

    let mut reg_a = initial.clone();
    reg_a
        .author_superseding_all(AuthoringPair::new(w_a, 2).unwrap(), Some("Same".to_string()))
        .unwrap();

    let mut reg_b = initial.clone();
    reg_b
        .author_superseding_all(AuthoringPair::new(w_b, 1).unwrap(), Some("Same".to_string()))
        .unwrap();

    // Writer C sees ONLY A's "Same" and edits it to "C edit".
    let mut reg_c = reg_a.clone();
    reg_c
        .author_superseding_all(AuthoringPair::new(w_c, 1).unwrap(), Some("C edit".to_string()))
        .unwrap();

    // Merging (A + B) then C must equal merging A + (B + C): B's "Same"
    // survives alongside C's "C edit" because C did not observe B.
    let order_ab_c = reg_a.merged(&reg_b).unwrap().merged(&reg_c).unwrap();
    let order_bc_a = reg_b.merged(&reg_c).unwrap().merged(&reg_a).unwrap();
    let order_ac_b = reg_a.merged(&reg_c).unwrap().merged(&reg_b).unwrap();
    assert_eq!(order_ab_c, order_bc_a);
    assert_eq!(order_ab_c, order_ac_b);
    assert_eq!(order_ab_c.candidates().len(), 2);
    assert_eq!(order_ab_c.candidates()[0].value.as_deref(), Some("C edit"));
    assert_eq!(order_ab_c.candidates()[1].value.as_deref(), Some("Same"));
    assert_eq!(order_ab_c.candidates()[1].author, AuthoringPair::new(w_b, 1).unwrap());

    // Conversely, a writer that observed BOTH equal candidates supersedes both.
    let mut observed_both = reg_a.merged(&reg_b).unwrap();
    observed_both
        .author_superseding_all(
            AuthoringPair::new(w_a, 3).unwrap(),
            Some("Updated after seeing both".to_string()),
        )
        .unwrap();
    let after_merge = observed_both.merged(&reg_b).unwrap().merged(&reg_a).unwrap();
    assert_eq!(after_merge.candidates().len(), 1);
    assert_eq!(
        after_merge.candidates()[0].value.as_deref(),
        Some("Updated after seeing both")
    );
}

#[test]
fn resolving_conflict_to_already_projected_value_still_clears_conflict() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let initial = make_single_book_and_highlight_initial(w_a);

    let mut rep_a = Replica::new(w_a, 3, initial.clone()).unwrap();
    let mut rep_b = Replica::new(w_b, 0, initial).unwrap();

    rep_a.mark_finished("b1").unwrap();
    rep_b
        .relocate_reading_state("b1", 55, Some("epubcfi(/6/18!/4/2/1:0)".to_string()))
        .unwrap();
    rep_a.set_highlight_note("h1", Some("Note A".to_string())).unwrap();
    rep_b.set_highlight_note("h1", Some("Note B".to_string())).unwrap();

    rep_a.merge_from(rep_b.state()).unwrap();
    assert!(rep_a.project().reading_states["b1"].has_conflict);
    assert!(rep_a.project().highlights["h1"].has_note_conflict);

    let shown_rs: Vec<AuthoringPair> = rep_a.state().reading_states["b1"]
        .position
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();
    let shown_notes: Vec<AuthoringPair> = rep_a.state().highlights["h1"]
        .note
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();

    // Pick the already-projected Finished position and already-projected "Note B".
    let resolved_rs = rep_a
        .resolve_reading_state(
            "b1",
            ReadingPosition::new(
                ReadingStatus::Finished,
                100,
                Some("epubcfi(/6/14!/4/2/1:0)".to_string()),
            )
            .unwrap(),
            &shown_rs,
        )
        .unwrap();
    let resolved_note = rep_a
        .resolve_highlight_note("h1", Some("Note B".to_string()), &shown_notes)
        .unwrap();
    assert!(resolved_rs);
    assert!(resolved_note);

    rep_b.merge_from(rep_a.state()).unwrap();
    assert_eq!(rep_a.state(), rep_b.state());
    assert!(!rep_b.project().reading_states["b1"].has_conflict);
    assert!(!rep_b.project().highlights["h1"].has_note_conflict);
}

#[test]
fn resolution_with_shown_basis_preserves_unseen_edit_whether_delivered_before_or_after_submit() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let w_c = WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap();
    let initial = make_single_book_and_highlight_initial(w_a);

    let run_timing = |deliver_c_before_submit: bool| -> ReplicaState {
        let mut rep_a = Replica::new(w_a, 3, initial.clone()).unwrap();
        let mut rep_b = Replica::new(w_b, 0, initial.clone()).unwrap();
        let mut rep_c = Replica::new(w_c, 0, initial.clone()).unwrap();

        rep_a.mark_finished("b1").unwrap();
        rep_b
            .relocate_reading_state("b1", 55, Some("epubcfi(/6/18!/4/2/1:0)".to_string()))
            .unwrap();
        rep_c
            .relocate_reading_state("b1", 62, Some("epubcfi(/6/21!/4/2/1:0)".to_string()))
            .unwrap();

        rep_a.set_highlight_note("h1", Some("Note A".to_string())).unwrap();
        rep_b.set_highlight_note("h1", Some("Note B".to_string())).unwrap();
        rep_c.set_highlight_note("h1", Some("Note C".to_string())).unwrap();

        // A sees B and displays A+B to the reader.
        rep_a.merge_from(rep_b.state()).unwrap();
        let shown_rs: Vec<AuthoringPair> = rep_a.state().reading_states["b1"]
            .position
            .candidates()
            .iter()
            .map(|c| c.author)
            .collect();
        let shown_notes: Vec<AuthoringPair> = rep_a.state().highlights["h1"]
            .note
            .candidates()
            .iter()
            .map(|c| c.author)
            .collect();

        if deliver_c_before_submit {
            rep_a.merge_from(rep_c.state()).unwrap();
        }

        rep_a
            .resolve_reading_state(
                "b1",
                ReadingPosition::new(
                    ReadingStatus::Reading,
                    55,
                    Some("epubcfi(/6/18!/4/2/1:0)".to_string()),
                )
                .unwrap(),
                &shown_rs,
            )
            .unwrap();
        rep_a
            .resolve_highlight_note("h1", Some("Resolved A + B".to_string()), &shown_notes)
            .unwrap();

        if !deliver_c_before_submit {
            rep_a.merge_from(rep_c.state()).unwrap();
        }

        rep_a.state().clone()
    };

    let c_before = run_timing(true);
    let c_after = run_timing(false);
    assert_eq!(c_before, c_after);

    let proj = c_before.project();
    assert!(proj.reading_states["b1"].has_conflict);
    assert_eq!(
        proj.reading_states["b1"].projected.as_ref().unwrap().progress,
        62
    );
    assert_eq!(proj.reading_states["b1"].alternates.len(), 1);
    assert_eq!(proj.reading_states["b1"].alternates[0].position.progress, 55);

    assert!(proj.highlights["h1"].has_note_conflict);
    assert_eq!(proj.highlights["h1"].note_variants.len(), 2);
    assert_eq!(
        proj.highlights["h1"].note_variants[0].value.as_deref(),
        Some("Note C")
    );
    assert_eq!(
        proj.highlights["h1"].note_variants[1].value.as_deref(),
        Some("Resolved A + B")
    );
}

#[test]
fn stale_or_empty_resolution_basis_fails_safely_without_bumping_counter() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let initial = make_single_book_and_highlight_initial(w_a);

    let mut rep_a = Replica::new(w_a, 3, initial.clone()).unwrap();
    let mut rep_b = Replica::new(w_b, 0, initial).unwrap();

    rep_a.mark_finished("b1").unwrap();
    rep_b
        .relocate_reading_state("b1", 55, Some("epubcfi(/6/18!/4/2/1:0)".to_string()))
        .unwrap();
    rep_a.set_highlight_note("h1", Some("Note A".to_string())).unwrap();
    rep_b.set_highlight_note("h1", Some("Note B1".to_string())).unwrap();

    // A displays A+B1 to the reader.
    rep_a.merge_from(rep_b.state()).unwrap();
    let shown_rs: Vec<AuthoringPair> = rep_a.state().reading_states["b1"]
        .position
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();
    let shown_notes: Vec<AuthoringPair> = rep_a.state().highlights["h1"]
        .note
        .candidates()
        .iter()
        .map(|c| c.author)
        .collect();

    // Before A submits, B advances both fields, making B1 stale on A.
    rep_b
        .relocate_reading_state("b1", 60, Some("epubcfi(/6/20!/4/2/1:0)".to_string()))
        .unwrap();
    rep_b
        .set_highlight_note("h1", Some("Note B2".to_string()))
        .unwrap();
    rep_a.merge_from(rep_b.state()).unwrap();

    let counter_before = rep_a.counter();

    let rs_err = rep_a
        .resolve_reading_state(
            "b1",
            ReadingPosition::new(
                ReadingStatus::Reading,
                55,
                Some("epubcfi(/6/18!/4/2/1:0)".to_string()),
            )
            .unwrap(),
            &shown_rs,
        )
        .unwrap_err();
    assert_eq!(
        rs_err,
        MergeError::MissingBaseCandidate {
            entity_id: "b1".to_string(),
            author: AuthoringPair::new(w_b, 1).unwrap(),
        }
    );

    let note_err = rep_a
        .resolve_highlight_note("h1", Some("Merged A + B1".to_string()), &shown_notes)
        .unwrap_err();
    assert_eq!(
        note_err,
        MergeError::MissingBaseCandidate {
            entity_id: "h1".to_string(),
            author: AuthoringPair::new(w_b, 2).unwrap(),
        }
    );

    let empty_rs_err = rep_a
        .resolve_reading_state(
            "b1",
            ReadingPosition::new(
                ReadingStatus::Finished,
                100,
                Some("epubcfi(/6/14!/4/2/1:0)".to_string()),
            )
            .unwrap(),
            &[],
        )
        .unwrap_err();
    assert_eq!(
        empty_rs_err,
        MergeError::EmptyResolutionBasis {
            entity_id: "b1".to_string(),
            field: "reading_state",
        }
    );

    let empty_note_err = rep_a
        .resolve_highlight_note("h1", Some("Empty".to_string()), &[])
        .unwrap_err();
    assert_eq!(
        empty_note_err,
        MergeError::EmptyResolutionBasis {
            entity_id: "h1".to_string(),
            field: "highlight.note",
        }
    );

    assert_eq!(rep_a.counter(), counter_before);
}

#[test]
fn open_session_turn_converges_identically_whether_remote_finished_arrives_before_or_after_first_turn()
{
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let fixture = load_fixture(FIXTURE_FILES[1].1);

    let run_timing = |sync_before_first_turn: bool| -> ReplicaState {
        let mut rep_a = Replica::new(w_a, 1, fixture.initial_state.clone()).unwrap();
        let mut rep_b = Replica::new(w_b, 0, fixture.initial_state.clone()).unwrap();

        // B opens the shared A:1 position at 42% (no edit emitted).
        assert!(!rep_b.open_book("book-dune").unwrap());
        assert_eq!(rep_b.counter(), 0);
        assert!(rep_b.open_session("book-dune").is_some());

        // A marks Finished -> A:2 superseding A:1.
        assert!(rep_a.mark_finished("book-dune").unwrap());

        if sync_before_first_turn {
            // A:2 arrives at B and prunes A:1 from B's register BEFORE B's first turn.
            assert!(rep_b.merge_from(rep_a.state()).unwrap());
            assert_eq!(rep_b.state().reading_states["book-dune"].position.candidates().len(), 1);
        }

        // B turns a page to 55% from its saved open session.
        assert!(
            rep_b
                .relocate_reading_state(
                    "book-dune",
                    55,
                    Some("epubcfi(/6/18!/4/2/1:0)".to_string()),
                )
                .unwrap()
        );

        if !sync_before_first_turn {
            assert!(rep_b.merge_from(rep_a.state()).unwrap());
        }
        assert!(rep_a.merge_from(rep_b.state()).unwrap());
        assert_eq!(rep_a.state(), rep_b.state());

        rep_b.state().clone()
    };

    let sync_before = run_timing(true);
    let sync_after = run_timing(false);
    assert_eq!(sync_before, sync_after);

    let record = &sync_before.reading_states["book-dune"];
    assert_eq!(record.position.candidates().len(), 2);
    let expected_sup = VersionVector::from_entries([(w_a, 1)].into_iter().collect());
    for candidate in record.position.candidates() {
        assert_eq!(candidate.supersedes, expected_sup);
    }

    let proj = record.project();
    assert!(proj.has_conflict);
    assert_eq!(
        proj.projected,
        Some(
            ReadingPosition::new(
                ReadingStatus::Finished,
                100,
                Some("epubcfi(/6/14!/4/2/1:0)".to_string()),
            )
            .unwrap()
        )
    );
    assert_eq!(proj.alternates.len(), 1);
    assert_eq!(proj.alternates[0].position.progress, 55);

    // Closing the book clears the open session so a subsequent open captures
    // the latest converged state instead of staying pinned to the old session.
    let mut rep_a = Replica::new(w_a, 1, fixture.initial_state.clone()).unwrap();
    let mut rep_b = Replica::new(w_b, 0, fixture.initial_state).unwrap();
    rep_b.open_book("book-dune").unwrap();
    rep_a.mark_finished("book-dune").unwrap();
    rep_b.merge_from(rep_a.state()).unwrap();
    assert!(rep_b.close_book("book-dune"));
    assert!(rep_b.open_session("book-dune").is_none());
    assert!(!rep_b.open_book("book-dune").unwrap());
    assert_eq!(
        rep_b.open_session("book-dune").unwrap().position.status,
        ReadingStatus::Finished
    );
}

#[test]
fn unresolved_conflict_guards_against_implicit_overwrite() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();

    let fixture = load_fixture(FIXTURE_FILES[1].1);
    let mut rep_a = Replica::new(w_a, 1, fixture.initial_state.clone()).unwrap();
    let mut rep_b = Replica::new(w_b, 0, fixture.initial_state).unwrap();
    rep_a.mark_finished("book-dune").unwrap();
    rep_b
        .relocate_reading_state("book-dune", 55, Some("epubcfi(/6/18!/4/2/1:0)".to_string()))
        .unwrap();
    rep_b.merge_from(rep_a.state()).unwrap();

    // Without an open session, relocate must reject implicit overwrite on conflict.
    let err = rep_b
        .relocate_reading_state("book-dune", 60, Some("epubcfi(/6/20!/4/2/1:0)".to_string()))
        .unwrap_err();
    assert_eq!(
        err,
        MergeError::UnresolvedConflict {
            entity_id: "book-dune".to_string(),
            field: "reading_state",
        }
    );

    let note_fixture = load_fixture(FIXTURE_FILES[7].1);
    let mut n_a = Replica::new(w_a, 4, note_fixture.initial_state.clone()).unwrap();
    let mut n_b = Replica::new(w_b, 0, note_fixture.initial_state).unwrap();
    n_a.set_highlight_note("hl-unresolved", Some("A".to_string()))
        .unwrap();
    n_b.set_highlight_note("hl-unresolved", Some("B".to_string()))
        .unwrap();
    n_a.merge_from(n_b.state()).unwrap();

    let note_err = n_a
        .set_highlight_note("hl-unresolved", Some("C".to_string()))
        .unwrap_err();
    assert_eq!(
        note_err,
        MergeError::UnresolvedConflict {
            entity_id: "hl-unresolved".to_string(),
            field: "highlight.note",
        }
    );
}

#[test]
fn validation_rejects_invalid_inputs_and_causal_violations() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();

    assert!(WriterId::parse("not-a-uuid").is_err());
    assert_eq!(AuthoringPair::new(w_a, 0), Err(MergeError::InvalidCounter(0)));
    assert_eq!(
        ReadingPosition::new(ReadingStatus::Reading, 101, None),
        Err(MergeError::InvalidProgress(101))
    );
    assert_eq!(
        ReadingPosition::new(ReadingStatus::Finished, 42, None),
        Err(MergeError::FinishedMustBeComplete(42))
    );

    // Book ID mismatch on direct ReadingStateRecord merge must error.
    let rs_a = ReadingStateRecord::new("book-a", FieldRegister::new()).unwrap();
    let rs_b = ReadingStateRecord::new("book-b", FieldRegister::new()).unwrap();
    assert_eq!(
        rs_a.clone().merge_into(&rs_b),
        Err(MergeError::BookIdMismatch {
            expected: "book-a".to_string(),
            actual: "book-b".to_string(),
        })
    );

    // Zero counters in deserialized VersionVector JSON are normalized away.
    let vv_from_json: VersionVector = serde_json::from_str(
        r#"{"10000000-0000-4000-8000-000000000001": 0, "7fffffff-0000-4000-8000-000000000002": 4}"#,
    )
    .unwrap();
    assert_eq!(vv_from_json.get(&w_a), 0);
    assert!(!vv_from_json.entries().contains_key(&w_a));
    assert_eq!(vv_from_json.get(&w_b), 4);

    let pair = AuthoringPair::new(w_a, 2).unwrap();
    let mut self_sup = VersionVector::new();
    self_sup.observe(w_a, 2);
    assert_eq!(
        FieldCandidate::new("blue".to_string(), pair, self_sup),
        Err(MergeError::SelfSupersedingCandidate { author: pair })
    );

    // Conflicting duplicate author must fail instead of silently picking one.
    let c1 = FieldCandidate::new("blue".to_string(), pair, VersionVector::new()).unwrap();
    let c2 = FieldCandidate::new("green".to_string(), pair, VersionVector::new()).unwrap();
    assert_eq!(
        FieldRegister::from_candidates(vec![c1, c2]),
        Err(MergeError::ConflictingDuplicateAuthor { author: pair })
    );

    // Single-writer causal monotonicity guard in author_based_on.
    let mut reg = FieldRegister::from_candidates(vec![
        FieldCandidate::new(
            "a1".to_string(),
            AuthoringPair::new(w_a, 1).unwrap(),
            VersionVector::new(),
        )
        .unwrap(),
        FieldCandidate::new(
            "b1".to_string(),
            AuthoringPair::new(w_b, 1).unwrap(),
            VersionVector::new(),
        )
        .unwrap(),
    ])
    .unwrap();
    let causal_err = reg
        .author_based_on(
            "entity-1",
            AuthoringPair::new(w_a, 2).unwrap(),
            "a2".to_string(),
            &[AuthoringPair::new(w_b, 1).unwrap()],
        )
        .unwrap_err();
    assert_eq!(
        causal_err,
        MergeError::CausalOrderViolation {
            author: AuthoringPair::new(w_a, 2).unwrap(),
            prior: AuthoringPair::new(w_a, 1).unwrap(),
        }
    );

    // Highlight anchor mismatch must error.
    let h1 = HighlightRecord {
        id: "hl-1".to_string(),
        book_id: "book-a".to_string(),
        cfi_range: "epubcfi(/6/2!/4/2/1:0,/4/2/1:5)".to_string(),
        text_content: Some("A".to_string()),
        color: FieldRegister::new(),
        note: FieldRegister::new(),
    };
    let mut h2 = h1.clone();
    h2.cfi_range = "epubcfi(/6/4!/4/2/1:0,/4/2/1:5)".to_string();
    assert_eq!(
        h1.clone().merge_into(&h2),
        Err(MergeError::HighlightAnchorMismatch {
            id: "hl-1".to_string(),
        })
    );
}

#[test]
fn version_vector_normalization_and_dominance() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();

    let mut entries = BTreeMap::new();
    entries.insert(w_a, 0);
    entries.insert(w_b, 3);
    let vv1 = VersionVector::from_entries(entries);
    assert_eq!(vv1.get(&w_a), 0);
    assert_eq!(vv1.get(&w_b), 3);
    assert!(!vv1.entries().contains_key(&w_a));

    let mut vv2 = VersionVector::new();
    vv2.observe(w_a, 2);
    vv2.observe(w_b, 1);

    let joined = vv1.merged(&vv2);
    assert_eq!(joined.get(&w_a), 2);
    assert_eq!(joined.get(&w_b), 3);
    assert!(joined.dominates(&vv1));
    assert!(joined.dominates(&vv2));
    assert!(!vv1.dominates(&vv2));
}
