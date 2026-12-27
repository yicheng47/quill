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

const M2B_FIXTURE_FILES: &[(&str, &str)] = &[
    (
        "01_book_metadata_and_shared_content_identity.json",
        include_str!("../fixtures/m2b/01_book_metadata_and_shared_content_identity.json"),
    ),
    (
        "02_bookmarks_epub_and_pdf_locators.json",
        include_str!("../fixtures/m2b/02_bookmarks_epub_and_pdf_locators.json"),
    ),
    (
        "03_vocab_two_offline_reviews_and_locators.json",
        include_str!("../fixtures/m2b/03_vocab_two_offline_reviews_and_locators.json"),
    ),
    (
        "04_collections_metadata_order_and_membership_remove_readd.json",
        include_str!("../fixtures/m2b/04_collections_metadata_order_and_membership_remove_readd.json"),
    ),
    (
        "05_chat_metadata_delayed_reply_and_tied_messages.json",
        include_str!("../fixtures/m2b/05_chat_metadata_delayed_reply_and_tied_messages.json"),
    ),
    (
        "06_delete_book_vs_stale_copy_suppresses_descendants.json",
        include_str!("../fixtures/m2b/06_delete_book_vs_stale_copy_suppresses_descendants.json"),
    ),
    (
        "07_delete_book_vs_new_annotation_survives.json",
        include_str!("../fixtures/m2b/07_delete_book_vs_new_annotation_survives.json"),
    ),
    (
        "08_keep_outlives_child_deletion_then_informed_delete.json",
        include_str!("../fixtures/m2b/08_keep_outlives_child_deletion_then_informed_delete.json"),
    ),
    (
        "09_delete_vs_concurrent_metadata_reading_and_chat_reply.json",
        include_str!("../fixtures/m2b/09_delete_vs_concurrent_metadata_reading_and_chat_reply.json"),
    ),
    (
        "10_unresolved_children_held_out_without_parent.json",
        include_str!("../fixtures/m2b/10_unresolved_children_held_out_without_parent.json"),
    ),
    (
        "11_late_parent_arrival_and_empty_replica_no_implicit_delete.json",
        include_str!("../fixtures/m2b/11_late_parent_arrival_and_empty_replica_no_implicit_delete.json"),
    ),
    (
        "12_delete_collection_vs_concurrent_membership_and_keep.json",
        include_str!("../fixtures/m2b/12_delete_collection_vs_concurrent_membership_and_keep.json"),
    ),
    (
        "13_split_delivery_delete_and_keep_carry_coverage.json",
        include_str!("../fixtures/m2b/13_split_delivery_delete_and_keep_carry_coverage.json"),
    ),
    (
        "14_deleted_competitor_filtered_across_metadata_note_reading_and_keep.json",
        include_str!(
            "../fixtures/m2b/14_deleted_competitor_filtered_across_metadata_note_reading_and_keep.json"
        ),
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

fn run_named_m2b_fixture(file_name: &str) {
    let (_, raw) = M2B_FIXTURE_FILES
        .iter()
        .find(|(name, _)| *name == file_name)
        .unwrap_or_else(|| panic!("M2b fixture {file_name} not registered"));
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
    let w_seed = WriterId::parse("00000000-0000-4000-8000-000000000001").unwrap();
    let mut initial = ReplicaState::new();
    initial.books.insert(
        "b1".to_string(),
        BookRecord {
            id: "b1".to_string(),
            format: BookFormat::Epub,
            file_ref: ContentRef::new("sha256:book-b1", 1024, "application/epub+zip").unwrap(),
            cover_ref: None,
            created_at: 1_700_000_000_000,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(
                    LifecycleState::alive(),
                    AuthoringPair::new(w_seed, 1).unwrap(),
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
            title: FieldRegister::from_candidate(
                FieldCandidate::new(
                    "Book 1".to_string(),
                    AuthoringPair::new(w_seed, 2).unwrap(),
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
            author: FieldRegister::from_candidate(
                FieldCandidate::new(
                    "Author 1".to_string(),
                    AuthoringPair::new(w_seed, 3).unwrap(),
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
            description: FieldRegister::new(),
            genre: FieldRegister::new(),
        },
    );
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
            created_at: None,
            lifecycle: FieldRegister::new(),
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
        created_at: None,
        lifecycle: FieldRegister::new(),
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

#[test]
fn m2b_fixture_01_book_metadata_and_shared_content_identity() {
    run_named_m2b_fixture("01_book_metadata_and_shared_content_identity.json");
}

#[test]
fn m2b_fixture_02_bookmarks_epub_and_pdf_locators() {
    run_named_m2b_fixture("02_bookmarks_epub_and_pdf_locators.json");
}

#[test]
fn m2b_fixture_03_vocab_two_offline_reviews_and_locators() {
    run_named_m2b_fixture("03_vocab_two_offline_reviews_and_locators.json");
}

#[test]
fn m2b_fixture_04_collections_metadata_order_and_membership_remove_readd() {
    run_named_m2b_fixture("04_collections_metadata_order_and_membership_remove_readd.json");
}

#[test]
fn m2b_fixture_05_chat_metadata_delayed_reply_and_tied_messages() {
    run_named_m2b_fixture("05_chat_metadata_delayed_reply_and_tied_messages.json");
}

#[test]
fn m2b_fixture_06_delete_book_vs_stale_copy_suppresses_descendants() {
    run_named_m2b_fixture("06_delete_book_vs_stale_copy_suppresses_descendants.json");
}

#[test]
fn m2b_fixture_07_delete_book_vs_new_annotation_survives() {
    run_named_m2b_fixture("07_delete_book_vs_new_annotation_survives.json");
}

#[test]
fn m2b_fixture_08_keep_outlives_child_deletion_then_informed_delete() {
    run_named_m2b_fixture("08_keep_outlives_child_deletion_then_informed_delete.json");
}

#[test]
fn m2b_fixture_09_delete_vs_concurrent_metadata_reading_and_chat_reply() {
    run_named_m2b_fixture("09_delete_vs_concurrent_metadata_reading_and_chat_reply.json");
}

#[test]
fn m2b_fixture_10_unresolved_children_held_out_without_parent() {
    run_named_m2b_fixture("10_unresolved_children_held_out_without_parent.json");
}

#[test]
fn m2b_fixture_11_late_parent_arrival_and_empty_replica_no_implicit_delete() {
    run_named_m2b_fixture("11_late_parent_arrival_and_empty_replica_no_implicit_delete.json");
}

#[test]
fn m2b_fixture_12_delete_collection_vs_concurrent_membership_and_keep() {
    run_named_m2b_fixture("12_delete_collection_vs_concurrent_membership_and_keep.json");
}

#[test]
fn m2b_fixture_13_split_delivery_delete_and_keep_carry_coverage() {
    run_named_m2b_fixture("13_split_delivery_delete_and_keep_carry_coverage.json");
}

#[test]
fn m2b_fixture_14_deleted_competitor_filtered_across_metadata_note_reading_and_keep() {
    run_named_m2b_fixture(
        "14_deleted_competitor_filtered_across_metadata_note_reading_and_keep.json",
    );
}

#[test]
fn m2b_fixture_directory_has_no_untested_files() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sync/fixtures/m2b");
    let on_disk: BTreeSet<String> = std::fs::read_dir(&dir)
        .expect("read fixtures/m2b directory")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".json"))
        .collect();
    let registered: BTreeSet<String> = M2B_FIXTURE_FILES
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    assert_eq!(on_disk, registered);
}

#[test]
fn split_chunk_field_scoped_deletion_does_not_suppress_unseen_earlier_counter_on_other_field() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();

    let mut rep_a = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-split".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:split", 4096, "application/epub+zip").unwrap(),
            None,
            1_700_000_000_000,
            "Original Title".to_string(),
            "Author".to_string(),
            None,
            None,
            Some(
                ReadingPosition::new(
                    ReadingStatus::Reading,
                    20,
                    Some("epubcfi(/6/4!/4/2/1:0)".to_string()),
                )
                .unwrap(),
            ),
        )
        .unwrap();

    let mut rep_b = Replica::new(w_b, 0, rep_a.state().clone()).unwrap();
    // B edits title at B:1 (catalog domain), then turns a page at B:2 (reading_states domain).
    rep_b
        .set_book_title("book-split", "Edited Title".to_string())
        .unwrap();
    rep_b
        .relocate_reading_state("book-split", 50, Some("epubcfi(/6/12!/4/2/1:0)".to_string()))
        .unwrap();

    // A observes ONLY B's reading_state chunk (B:2), NOT B's title edit (B:1), then deletes.
    let reading_only = rep_b.state().filter_domains(&[SyncDomain::ReadingStates]);
    rep_a.merge_from(&reading_only).unwrap();
    assert!(rep_a.delete_book("book-split").unwrap());

    // Now full B arrives on A and full A arrives on B in both orders.
    let merged_ab = rep_a.state().merged(rep_b.state()).unwrap();
    let merged_ba = rep_b.state().merged(rep_a.state()).unwrap();
    assert_eq!(merged_ab, merged_ba);

    // B:1 on `title` was NOT observed by A's delete even though B:2 on `reading_state` was!
    let proj = merged_ab.project();
    let book = proj
        .books
        .get("book-split")
        .expect("unseen title edit B:1 must keep book alive");
    assert_eq!(book.title.as_deref(), Some("Edited Title"));
    let survival = book.survived_deletion.as_ref().expect("survival reason");
    assert_eq!(
        survival.causes,
        vec![SurvivalCause::ConcurrentFieldEdit {
            field: "title".to_string(),
            author: AuthoringPair::new(w_b, 1).unwrap(),
        }]
    );
}

#[test]
fn deleting_surviving_child_without_prior_keep_allows_parent_deletion_to_take_effect() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();

    let mut rep_a = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-1".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:book-1", 4096, "application/epub+zip").unwrap(),
            None,
            1_700_000_000_000,
            "Book 1".to_string(),
            "Author".to_string(),
            None,
            None,
            None,
        )
        .unwrap();

    let mut rep_b = Replica::new(w_b, 0, rep_a.state().clone()).unwrap();
    rep_a.delete_book("book-1").unwrap();
    rep_b
        .create_highlight(
            "hl-save".to_string(),
            "book-1".to_string(),
            "epubcfi(/6/4!/4/2/1:0,/4/2/1:5)".to_string(),
            Some("Quote".to_string()),
            "yellow".to_string(),
            None,
            Some(1_700_000_001_000),
        )
        .unwrap();

    rep_a.merge_from(rep_b.state()).unwrap();
    rep_b.merge_from(rep_a.state()).unwrap();
    assert!(rep_a.project().books.contains_key("book-1"));
    assert!(rep_a.project().books["book-1"].survived_deletion.is_some());

    // Delete `hl-save` WITHOUT pressing Keep on `book-1` first.
    rep_b.delete_highlight("hl-save").unwrap();
    rep_a.merge_from(rep_b.state()).unwrap();
    assert_eq!(rep_a.state(), rep_b.state());

    let proj = rep_a.project();
    assert!(!proj.books.contains_key("book-1"));
    assert!(!proj.highlights.contains_key("hl-save"));
    assert!(proj.content_refs.is_empty());
    assert_eq!(
        proj.suppressed_entities,
        vec![
            EntityRef::Book {
                id: "book-1".to_string(),
            },
            EntityRef::Highlight {
                id: "hl-save".to_string(),
            },
        ]
    );
}

#[test]
fn concurrent_keep_and_unseen_delete_both_survive_until_informed_resolution() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let w_c = WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap();

    let mut rep_a = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-1".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:book-1", 4096, "application/epub+zip").unwrap(),
            None,
            1_700_000_000_000,
            "Book 1".to_string(),
            "Author".to_string(),
            None,
            None,
            None,
        )
        .unwrap();

    let mut rep_b = Replica::new(w_b, 0, rep_a.state().clone()).unwrap();
    let mut rep_c = Replica::new(w_c, 0, rep_a.state().clone()).unwrap();

    // A deletes book-1 (A:4); B adds a highlight; C independently deletes book-1 (C:1).
    rep_a.delete_book("book-1").unwrap();
    let del_a = AuthoringPair::new(w_a, 4).unwrap();
    rep_b
        .create_highlight(
            "hl-b".to_string(),
            "book-1".to_string(),
            "epubcfi(/6/4!/4/2/1:0,/4/2/1:5)".to_string(),
            None,
            "blue".to_string(),
            None,
            Some(1_700_000_001_000),
        )
        .unwrap();
    rep_c.delete_book("book-1").unwrap();
    let del_c = AuthoringPair::new(w_c, 1).unwrap();

    // A sees B (NOT C) and presses Keep superseding only del_a, then B deletes hl-b.
    rep_a.merge_from(rep_b.state()).unwrap();
    rep_a.keep_book("book-1", &[del_a]).unwrap();
    let keep_a = AuthoringPair::new(w_a, 5).unwrap();
    rep_b.merge_from(rep_a.state()).unwrap();
    rep_b.delete_highlight("hl-b").unwrap();

    // Merge all three in both orders: unseen del_c stays visible alongside keep_a,
    // and keep_a keeps book-1 alive even though hl-b is deleted!
    let m1 = rep_a
        .state()
        .merged(rep_b.state())
        .unwrap()
        .merged(rep_c.state())
        .unwrap();
    let m2 = rep_c
        .state()
        .merged(rep_b.state())
        .unwrap()
        .merged(rep_a.state())
        .unwrap();
    assert_eq!(m1, m2);

    let proj = m1.project();
    let survival = proj.books["book-1"]
        .survived_deletion
        .as_ref()
        .expect("unseen concurrent delete C:1 must not be silently dropped");
    assert_eq!(survival.deletion_authors, vec![del_c]);
    assert_eq!(
        survival.causes,
        vec![SurvivalCause::ConcurrentKeep { author: keep_a }]
    );

    // Second Keep seeing del_c clears the conflict cleanly.
    let mut rep_a_keep = Replica::new(w_a, rep_a.counter(), m1.clone()).unwrap();
    rep_a_keep.keep_book("book-1", &[del_c]).unwrap();
    assert!(rep_a_keep.project().books["book-1"].survived_deletion.is_none());

    // Conversely, an informed delete seeing both del_c and keep_a removes book-1.
    let mut rep_a_del = Replica::new(w_a, rep_a.counter(), m1).unwrap();
    rep_a_del.delete_book("book-1").unwrap();
    assert!(!rep_a_del.project().books.contains_key("book-1"));
    assert!(rep_a_del.project().content_refs.is_empty());
}

#[test]
fn stale_or_invalid_keep_basis_fails_safely_without_bumping_counter() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let mut rep_a = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-1".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:book-1", 4096, "application/epub+zip").unwrap(),
            None,
            1_700_000_000_000,
            "Book 1".to_string(),
            "Author".to_string(),
            None,
            None,
            None,
        )
        .unwrap();

    let alive_pair = AuthoringPair::new(w_a, 1).unwrap();
    let counter_before = rep_a.counter();

    assert_eq!(
        rep_a.keep_book("book-1", &[]),
        Err(MergeError::EmptyKeepBasis {
            kind: "book",
            id: "book-1".to_string(),
        })
    );
    assert_eq!(
        rep_a.keep_book("book-1", &[alive_pair]),
        Err(MergeError::KeepBasisNotDeletion {
            kind: "book",
            id: "book-1".to_string(),
            author: alive_pair,
        })
    );
    assert_eq!(
        rep_a.keep_book("book-1", &[AuthoringPair::new(w_a, 99).unwrap()]),
        Err(MergeError::MissingBaseCandidate {
            entity_id: "book-1".to_string(),
            author: AuthoringPair::new(w_a, 99).unwrap(),
        })
    );
    assert_eq!(rep_a.counter(), counter_before);
}

#[test]
fn missing_rows_and_empty_replica_never_create_deletions_and_late_parent_transition() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();

    let mut rep_a = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-1".to_string(),
            BookFormat::Pdf,
            ContentRef::new("sha256:pdf-1", 2048, "application/pdf").unwrap(),
            None,
            1_700_000_000_000,
            "Paper".to_string(),
            "Author".to_string(),
            None,
            None,
            Some(ReadingPosition::new(ReadingStatus::Reading, 45, Some("pdf:v1:p9".to_string())).unwrap()),
        )
        .unwrap();
    rep_a
        .create_bookmark(
            "bm-1".to_string(),
            "book-1".to_string(),
            "pdf:v1:p9".to_string(),
            Some("Theorem 1".to_string()),
            1_700_000_001_000,
        )
        .unwrap();

    // Merging an empty replica (missing rows/files) into A changes nothing and deletes nothing.
    let empty = ReplicaState::new();
    let before = rep_a.state().clone();
    assert!(!rep_a.merge_from(&empty).unwrap());
    assert_eq!(rep_a.state(), &before);
    assert!(rep_a.project().suppressed_entities.is_empty());

    // Delivering children before parent book holds them out of visible tables without deleting.
    let mut rep_b = Replica::new(w_b, 0, ReplicaState::new()).unwrap();
    let children_only = rep_a
        .state()
        .filter_domains(&[SyncDomain::ReadingStates, SyncDomain::Bookmarks]);
    assert!(rep_b.merge_from(&children_only).unwrap());
    let mid_proj = rep_b.project();
    assert!(mid_proj.books.is_empty());
    assert!(mid_proj.reading_states.is_empty());
    assert!(mid_proj.bookmarks.is_empty());
    assert!(mid_proj.suppressed_entities.is_empty());
    assert_eq!(mid_proj.unresolved_children.len(), 2);

    // Late arrival of parent book resolves all children and converges identically to A.
    let books_only = rep_a.state().filter_domains(&[SyncDomain::Books]);
    assert!(rep_b.merge_from(&books_only).unwrap());
    assert_eq!(rep_b.state(), rep_a.state());
    let final_proj = rep_b.project();
    assert!(final_proj.unresolved_children.is_empty());
    assert_eq!(final_proj.books.len(), 1);
    assert_eq!(final_proj.reading_states["book-1"].projected.as_ref().unwrap().progress, 45);
    assert_eq!(final_proj.bookmarks["bm-1"].cfi, "pdf:v1:p9");
}

#[test]
fn suppressed_entity_guards_and_m2b_validation_errors() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let mut rep = Replica::new(w_a, 0, ReplicaState::new()).unwrap();

    assert!(ContentRef::new(" ", 10, "application/pdf").is_err());
    assert!(ContentRef::new("sha256:x", 10, "").is_err());

    rep.create_book(
        "book-1".to_string(),
        BookFormat::Epub,
        ContentRef::new("sha256:b1", 100, "application/epub+zip").unwrap(),
        None,
        1000,
        "Title".to_string(),
        "Author".to_string(),
        None,
        None,
        Some(ReadingPosition::new(ReadingStatus::Reading, 10, None).unwrap()),
    )
    .unwrap();
    assert_eq!(
        rep.create_book(
            "book-1".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:b1", 100, "application/epub+zip").unwrap(),
            None,
            1000,
            "Dup".to_string(),
            "Author".to_string(),
            None,
            None,
            None,
        ),
        Err(MergeError::DuplicateEntityId {
            kind: "book",
            id: "book-1".to_string(),
        })
    );

    rep.delete_book("book-1").unwrap();
    let counter_after_delete = rep.counter();

    assert_eq!(
        rep.set_book_title("book-1", "Blocked".to_string()),
        Err(MergeError::EntityDeleted {
            kind: "book",
            id: "book-1".to_string(),
        })
    );
    assert_eq!(
        rep.mark_finished("book-1"),
        Err(MergeError::EntityDeleted {
            kind: "book",
            id: "book-1".to_string(),
        })
    );
    assert_eq!(rep.counter(), counter_after_delete);

    // ChatMessageRecord rejects order 0 and empty role.
    let bad_msg = ChatMessageRecord {
        id: "m0".to_string(),
        chat_id: "c1".to_string(),
        role: "user".to_string(),
        content: "hi".to_string(),
        context: None,
        metadata: None,
        order: 0,
        created_at: 1000,
        lifecycle: FieldRegister::new(),
    };
    assert_eq!(bad_msg.validate(), Err(MergeError::InvalidMessageOrder(0)));

    let bad_role = ChatMessageRecord {
        order: 1,
        role: "  ".to_string(),
        ..bad_msg
    };
    assert_eq!(
        bad_role.validate(),
        Err(MergeError::InvalidMessageRole {
            id: "m0".to_string(),
        })
    );

    // ReviewCounter rejects overflow.
    let mut rc = ReviewCounter::new(u64::MAX);
    assert_eq!(
        rc.increment(w_a, "v1"),
        Err(MergeError::ReviewCountOverflow {
            id: "v1".to_string(),
        })
    );

    // ReviewCounter strips zero entries on normalize and ignores zeros on merge.
    let mut rc_zero = ReviewCounter {
        base_count: 1,
        writer_increments: BTreeMap::from([(w_a, 0)]),
    };
    let mut rc_clean = ReviewCounter::new(1);
    assert!(!rc_clean.merge_into(&rc_zero, "v1").unwrap());
    assert!(rc_clean.writer_increments.is_empty());
    rc_zero.normalize();
    assert!(rc_zero.writer_increments.is_empty());

    // Anchor and key mismatches fail cleanly across M2b record types.
    let b1 = BookRecord {
        id: "b1".to_string(),
        format: BookFormat::Epub,
        file_ref: ContentRef::new("sha256:a", 10, "application/epub+zip").unwrap(),
        cover_ref: None,
        created_at: 1000,
        lifecycle: FieldRegister::new(),
        title: FieldRegister::new(),
        author: FieldRegister::new(),
        description: FieldRegister::new(),
        genre: FieldRegister::new(),
    };
    let mut b2 = b1.clone();
    b2.file_ref = ContentRef::new("sha256:b", 10, "application/epub+zip").unwrap();
    assert_eq!(
        b1.clone().merge_into(&b2),
        Err(MergeError::EntityAnchorMismatch {
            kind: "book",
            id: "b1".to_string(),
        })
    );

    let m1 = CollectionMembershipRecord {
        collection_id: "c1".to_string(),
        book_id: "b1".to_string(),
        state: FieldRegister::new(),
    };
    let m2 = CollectionMembershipRecord {
        collection_id: "c1".to_string(),
        book_id: "b2".to_string(),
        state: FieldRegister::new(),
    };
    assert_eq!(
        m1.clone().merge_into(&m2),
        Err(MergeError::MembershipKeyMismatch {
            collection_id: "c1".to_string(),
            book_id: "b1".to_string(),
        })
    );

    // Failed ReplicaState::merge_into must leave target state completely untouched.
    let mut target = ReplicaState::new();
    target.books.insert("b1".to_string(), b1.clone());
    let before_target = target.clone();
    let mut incoming = ReplicaState::new();
    let mut extra_book = b1.clone();
    extra_book.id = "b0".to_string();
    incoming.books.insert("b0".to_string(), extra_book);
    incoming.books.insert("b1".to_string(), b2);
    assert_eq!(
        target.merge_into(&incoming),
        Err(MergeError::EntityAnchorMismatch {
            kind: "book",
            id: "b1".to_string(),
        })
    );
    assert_eq!(target, before_target);
}

#[test]
fn independent_concurrent_collection_adds_still_yield_to_concurrent_removal_until_readded() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let w_c = WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap();

    let mut seed = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    seed.create_book(
        "b1".to_string(),
        BookFormat::Epub,
        ContentRef::new("sha256:b1", 100, "application/epub+zip").unwrap(),
        None,
        1000,
        "Book 1".to_string(),
        "Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();
    seed.create_collection("c1".to_string(), "Col".to_string(), 0, 1000)
        .unwrap();

    let mut rep_a = seed.clone();
    let mut rep_b = Replica::new(w_b, 0, seed.state().clone()).unwrap();
    let mut rep_c = Replica::new(w_c, 0, seed.state().clone()).unwrap();

    // A adds b1, B sees A's add and removes b1; C independently adds b1 offline.
    assert!(rep_a.add_book_to_collection("c1", "b1").unwrap());
    rep_b.merge_from(rep_a.state()).unwrap();
    assert!(rep_b.remove_book_from_collection("c1", "b1").unwrap());
    assert!(rep_c.add_book_to_collection("c1", "b1").unwrap());

    // All three merge orders converge on concurrent removal winning.
    let m_abc = rep_a
        .state()
        .merged(rep_b.state())
        .unwrap()
        .merged(rep_c.state())
        .unwrap();
    let m_cba = rep_c
        .state()
        .merged(rep_b.state())
        .unwrap()
        .merged(rep_a.state())
        .unwrap();
    assert_eq!(m_abc, m_cba);
    assert!(m_abc.project().collection_memberships.is_empty());
    assert!(m_abc.project().collections["c1"].book_ids.is_empty());

    // After observing the converged removal, C explicitly re-adds b1 -> Present wins.
    rep_c.merge_from(&m_abc).unwrap();
    assert!(rep_c.add_book_to_collection("c1", "b1").unwrap());
    let final_state = rep_c
        .state()
        .merged(rep_a.state())
        .unwrap()
        .merged(rep_b.state())
        .unwrap();
    assert_eq!(
        final_state.project().collections["c1"].book_ids,
        vec!["b1".to_string()]
    );
}

#[test]
fn covered_competitor_does_not_block_edits_or_conflict_resolution_by_deleter_writer() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let w_c = WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap();

    let mut rep_a = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-1".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:book-1", 1000, "application/epub+zip").unwrap(),
            None,
            1000,
            "Seed Title".to_string(),
            "Seed Author".to_string(),
            None,
            None,
            Some(
                ReadingPosition::new(
                    ReadingStatus::Reading,
                    40,
                    Some("epubcfi(/6/10!/4/2/1:0)".to_string()),
                )
                .unwrap(),
            ),
        )
        .unwrap();
    rep_a
        .create_highlight(
            "hl-1".to_string(),
            "book-1".to_string(),
            "epubcfi(/6/10!/4/2/1:0,/4/2/1:10)".to_string(),
            Some("Quote".to_string()),
            "yellow".to_string(),
            Some("Seed note".to_string()),
            Some(1000),
        )
        .unwrap();

    let mut rep_b = Replica::new(w_b, 0, rep_a.state().clone()).unwrap();
    let mut rep_c = Replica::new(w_c, 0, rep_a.state().clone()).unwrap();

    // High-UUID C marks book-1 finished & deletes book-1 (and hl-1 after editing note).
    rep_c.mark_finished("book-1").unwrap();
    rep_c
        .set_highlight_note("hl-1", Some("Deleted note".to_string()))
        .unwrap();
    rep_c.delete_book("book-1").unwrap();

    // Lower-UUID B concurrently turns page to 55% and edits hl-1 note; A also edits hl-1 note.
    rep_b
        .relocate_reading_state("book-1", 55, Some("epubcfi(/6/14!/4/2/1:0)".to_string()))
        .unwrap();
    rep_b
        .set_highlight_note("hl-1", Some("Note B".to_string()))
        .unwrap();
    rep_a
        .set_highlight_note("hl-1", Some("Note A".to_string()))
        .unwrap();

    // Merge all three onto C (the writer that authored the covered competitors!).
    rep_c.merge_from(rep_b.state()).unwrap();
    rep_c.merge_from(rep_a.state()).unwrap();

    let proj = rep_c.project();
    // Reading state has only ONE uncovered candidate (B: 55%), so no phantom conflict.
    assert!(!proj.reading_states["book-1"].has_conflict);
    assert_eq!(
        proj.reading_states["book-1"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        55
    );

    // Highlight note has TWO uncovered candidates (Note B and Note A) — NOT "Deleted note"!
    let hl_proj = &proj.highlights["hl-1"];
    assert!(hl_proj.has_note_conflict);
    let shown_notes: Vec<Option<&str>> = hl_proj
        .note_variants
        .iter()
        .map(|v| v.value.as_deref())
        .collect();
    assert_eq!(shown_notes, vec![Some("Note B"), Some("Note A")]);

    // C can relocate reading state directly without tripping UnresolvedConflict from C's own deleted Finished.
    assert!(
        rep_c
            .relocate_reading_state("book-1", 62, Some("epubcfi(/6/18!/4/2/1:0)".to_string()))
            .unwrap()
    );
    assert_eq!(
        rep_c.project().reading_states["book-1"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        62
    );

    // C can resolve the highlight note conflict using ONLY the displayed uncovered authors
    // without tripping CausalOrderViolation on C's own covered "Deleted note".
    let shown_authors: Vec<AuthoringPair> = hl_proj
        .note_variants
        .iter()
        .flat_map(|v| v.authors.iter().copied())
        .collect();
    assert!(
        rep_c
            .resolve_highlight_note("hl-1", Some("Merged A + B".to_string()), &shown_authors)
            .unwrap()
    );
    assert!(!rep_c.project().highlights["hl-1"].has_note_conflict);
    assert_eq!(
        rep_c.project().highlights["hl-1"].note.as_deref(),
        Some("Merged A + B")
    );
}

#[test]
fn add_chat_message_overflow_at_u64_max_leaves_state_and_counter_unchanged() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("20000000-0000-4000-8000-000000000002").unwrap();

    let mut rep = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "book-1".to_string(),
        BookFormat::Epub,
        ContentRef::new("sha256:chat-overflow", 1024, "application/epub+zip").unwrap(),
        None,
        1_700_000_000_000,
        "Book".to_string(),
        "Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();
    rep.create_chat(
        "chat-1".to_string(),
        "book-1".to_string(),
        "Overflow Thread".to_string(),
        None,
        false,
        None,
        1_700_000_000_100,
    )
    .unwrap();

    // Merge a valid remote message carrying `order = u64::MAX`.
    let mut remote = ReplicaState::new();
    let max_author = AuthoringPair::new(w_b, 1).unwrap();
    let max_msg = ChatMessageRecord {
        id: "msg-max".to_string(),
        chat_id: "chat-1".to_string(),
        role: "user".to_string(),
        content: "At u64::MAX".to_string(),
        context: None,
        metadata: None,
        order: u64::MAX,
        created_at: 1_700_000_000_200,
        lifecycle: FieldRegister::from_candidate(
            FieldCandidate::new(LifecycleState::alive(), max_author, VersionVector::new()).unwrap(),
        )
        .unwrap(),
    };
    max_msg.validate().unwrap();
    remote.chat_messages.insert(max_msg.id.clone(), max_msg);
    rep.merge_from(&remote).unwrap();

    let counter_before = rep.counter();
    let state_before = rep.state().clone();

    let err = rep
        .add_chat_message(
            "msg-overflow".to_string(),
            "chat-1".to_string(),
            "assistant".to_string(),
            "Would overflow".to_string(),
            None,
            None,
            1_700_000_000_300,
        )
        .unwrap_err();
    assert_eq!(err, MergeError::InvalidMessageOrder(0));
    assert_eq!(rep.counter(), counter_before);
    assert_eq!(rep.state(), &state_before);
}

#[test]
fn i1_parity_counter_overflow_leaves_state_and_counter_intact() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let mut rep = Replica::new(w_a, u64::MAX - 1, ReplicaState::new()).unwrap();
    let state_before = rep.state().clone();

    // Creating a book needs 3 counters (lifecycle, title, author) and must fail atomically.
    let err = rep
        .create_book(
            "b1".to_string(),
            BookFormat::Epub,
            ContentRef::new("sha256:b1", 100, "application/epub+zip").unwrap(),
            None,
            1000,
            "Book".to_string(),
            "Author".to_string(),
            None,
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(err, MergeError::InvalidCounter(0));
    assert_eq!(rep.counter(), u64::MAX - 1);
    assert_eq!(*rep.state(), state_before);

    let mut at_max = Replica::new(w_a, u64::MAX, ReplicaState::new()).unwrap();
    let err = at_max
        .create_collection("col-1".to_string(), "Favorites".to_string(), 0, 1000)
        .unwrap_err();
    assert_eq!(err, MergeError::InvalidCounter(0));
    assert_eq!(at_max.counter(), u64::MAX);
    assert!(at_max.state().collections.is_empty());
}

#[test]
fn i1_parity_nfc_and_nfd_text_remain_distinct_across_notes_and_locators() {
    let w_a = WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap();
    let w_b = WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap();
    let nfc = "caf\u{00e9}";
    let nfd = "cafe\u{0301}";
    assert_ne!(nfc.as_bytes(), nfd.as_bytes());

    let mut seed = Replica::new(w_a, 0, ReplicaState::new()).unwrap();
    seed.create_book(
        "b1".to_string(),
        BookFormat::Epub,
        ContentRef::new("sha256:b1", 100, "application/epub+zip").unwrap(),
        None,
        1000,
        nfc.to_string(),
        "Author".to_string(),
        None,
        None,
        Some(ReadingPosition::new(ReadingStatus::Reading, 10, Some(format!("epubcfi(/6/2[{nfc}])"))).unwrap()),
    )
    .unwrap();
    seed.create_highlight(
        "h1".to_string(),
        "b1".to_string(),
        format!("epubcfi(/6/4[{nfc}]!/4/2)"),
        Some(nfc.to_string()),
        "yellow".to_string(),
        None,
        Some(1000),
    )
    .unwrap();

    let mut rep_a = seed.clone();
    let mut rep_b = Replica::new(w_b, 0, seed.state().clone()).unwrap();

    assert!(rep_a.set_highlight_note("h1", Some(nfc.to_string())).unwrap());
    assert!(rep_b.set_highlight_note("h1", Some(nfd.to_string())).unwrap());
    assert!(rep_a
        .relocate_reading_state("b1", 40, Some(format!("epubcfi(/6/4[{nfc}])")))
        .unwrap());
    assert!(rep_b
        .relocate_reading_state("b1", 40, Some(format!("epubcfi(/6/4[{nfd}])")))
        .unwrap());

    rep_a.merge_from(rep_b.state()).unwrap();
    let proj = rep_a.project();
    assert!(proj.highlights["h1"].has_note_conflict);
    assert_eq!(proj.highlights["h1"].note_variants.len(), 2);
    assert!(proj.reading_states["b1"].has_conflict);
    assert_eq!(proj.reading_states["b1"].alternates.len(), 1);
}
