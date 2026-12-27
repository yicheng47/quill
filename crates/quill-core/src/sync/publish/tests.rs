use std::collections::BTreeMap;

use crate::sync::format::{
    encode_writer_generation, next_generation, verify_blob_bytes, FormatError, LibraryId,
    ObjectKey, Sha256Digest, MAX_WIRE_INT,
};
use crate::sync::merge::{
    BookFormat, ContentRef, ReadingPosition, ReadingStatus, Replica, ReplicaState, WriterId,
};

use super::*;

fn lib_id(raw: &str) -> LibraryId {
    LibraryId::parse(raw).unwrap()
}

fn writer_a() -> WriterId {
    WriterId::parse("10000000-0000-4000-8000-000000000001").unwrap()
}

fn writer_b() -> WriterId {
    WriterId::parse("7fffffff-0000-4000-8000-000000000002").unwrap()
}

fn writer_c() -> WriterId {
    WriterId::parse("80000000-0000-4000-8000-000000000003").unwrap()
}

fn make_blob(bytes: &[u8], media_type: &str) -> (ContentRef, Sha256Digest, Vec<u8>) {
    let digest = Sha256Digest::from_bytes(bytes);
    let content_ref = ContentRef::new(digest.as_prefixed_str(), bytes.len() as u64, media_type)
        .expect("valid synthetic content ref");
    (content_ref, digest, bytes.to_vec())
}

fn build_multi_book_library(writer: WriterId) -> (Replica, BTreeMap<Sha256Digest, Vec<u8>>) {
    let mut local_blobs = BTreeMap::new();
    let (epub_ref, epub_digest, epub_bytes) =
        make_blob(b"PK\x03\x04synthetic-dune-epub-bytes-v1", "application/epub+zip");
    let (cover_ref, cover_digest, cover_bytes) =
        make_blob(b"\xFF\xD8\xFF\xE0synthetic-dune-cover-jpeg", "image/jpeg");
    let (pdf_ref, pdf_digest, pdf_bytes) =
        make_blob(b"%PDF-1.7\nsynthetic-spec-pdf-bytes\n%%EOF", "application/pdf");

    local_blobs.insert(epub_digest, epub_bytes);
    local_blobs.insert(cover_digest, cover_bytes);
    local_blobs.insert(pdf_digest, pdf_bytes);

    let mut rep = Replica::new(writer, 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "book-dune".to_string(),
        BookFormat::Epub,
        epub_ref,
        Some(cover_ref),
        1_700_000_001_000,
        "Dune".to_string(),
        "Frank Herbert".to_string(),
        Some("Arrakis chronicle".to_string()),
        Some("Sci-Fi".to_string()),
        Some(
            ReadingPosition::new(
                ReadingStatus::Reading,
                25,
                Some("epubcfi(/6/4!/4/2/1:0)".to_string()),
            )
            .unwrap(),
        ),
    )
    .unwrap();
    rep.create_book(
        "book-spec".to_string(),
        BookFormat::Pdf,
        pdf_ref,
        None,
        1_700_000_002_000,
        "Sync Spec".to_string(),
        "Quill Team".to_string(),
        None,
        Some("Engineering".to_string()),
        Some(
            ReadingPosition::new(
                ReadingStatus::Reading,
                10,
                Some("pdf:v1:p2:0,0,100,100".to_string()),
            )
            .unwrap(),
        ),
    )
    .unwrap();
    rep.create_highlight(
        "hl-1".to_string(),
        "book-dune".to_string(),
        "epubcfi(/6/4!/4/6/1:0,/4/6/1:24)".to_string(),
        Some("Fear is the mind-killer.".to_string()),
        "yellow".to_string(),
        Some("Litany against fear".to_string()),
        Some(1_700_000_003_000),
    )
    .unwrap();
    rep.create_chat(
        "chat-dune".to_string(),
        "book-dune".to_string(),
        "Ecology discussion".to_string(),
        Some("gpt-5".to_string()),
        true,
        None,
        1_700_000_004_000,
    )
    .unwrap();
    rep.add_chat_message(
        "msg-dune-1".to_string(),
        "chat-dune".to_string(),
        "user".to_string(),
        "Explain the sandworm lifecycle.".to_string(),
        None,
        None,
        1_700_000_005_000,
    )
    .unwrap();
    rep.create_chat(
        "chat-spec".to_string(),
        "book-spec".to_string(),
        "Format review".to_string(),
        None,
        false,
        None,
        1_700_000_006_000,
    )
    .unwrap();
    rep.add_chat_message(
        "msg-spec-1".to_string(),
        "chat-spec".to_string(),
        "user".to_string(),
        "Check chunk reuse.".to_string(),
        None,
        None,
        1_700_000_007_000,
    )
    .unwrap();

    (rep, local_blobs)
}

#[test]
fn provider_immutable_create_idempotent_retry_and_divergent_rejection() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-provider-01");
    let key = ObjectKey::manifest(library, writer_a(), 1).unwrap();
    let payload_a = br#"{"example":"alpha"}"#;
    let payload_b = br#"{"example":"beta"}"#;

    // 1. Create stages locally; it is NOT remotely confirmed or readable yet.
    let put1 = provider.put_immutable(&key, payload_a).unwrap();
    let transfer_id = match put1 {
        PutOutcome::Staged { transfer_id, meta } => {
            assert_eq!(meta, ObjectMeta::from_bytes(payload_a));
            transfer_id
        }
        other => panic!("expected Staged, got {other:?}"),
    };
    assert!(matches!(
        provider.confirmation_status(&key).unwrap(),
        ConfirmationStatus::Staged {
            transfer_id: tid, ..
        } if tid == transfer_id
    ));
    assert!(provider.head(&key).unwrap().is_none());
    assert!(matches!(provider.get(&key), Err(ProviderError::NotFound { .. })));

    // 2. Idempotent retry of identical bytes while staged returns AlreadyStaged.
    let retry_staged = provider.put_immutable(&key, payload_a).unwrap();
    assert_eq!(
        retry_staged,
        PutOutcome::AlreadyStaged {
            transfer_id,
            meta: ObjectMeta::from_bytes(payload_a),
        }
    );

    // 3. Divergent bytes at an occupied staged key fail closed.
    let err = provider.put_immutable(&key, payload_b).unwrap_err();
    assert!(matches!(err, ProviderError::OccupiedKeyConflict { .. }));

    // 4. Confirm remotely -> now readable and confirmed.
    assert_eq!(provider.confirm_key(&key).unwrap(), ConfirmAction::Confirmed);
    assert_eq!(
        provider.confirmation_status(&key).unwrap(),
        ConfirmationStatus::Confirmed {
            meta: ObjectMeta::from_bytes(payload_a),
        }
    );
    assert_eq!(provider.get(&key).unwrap(), payload_a);

    // 5. Repeated confirmation is a pure idempotent no-op.
    assert_eq!(
        provider.confirm_key(&key).unwrap(),
        ConfirmAction::RepeatedConfirmation
    );

    // 6. Idempotent retry of identical bytes after confirmation returns AlreadyConfirmed.
    assert_eq!(
        provider.put_immutable(&key, payload_a).unwrap(),
        PutOutcome::AlreadyConfirmed {
            meta: ObjectMeta::from_bytes(payload_a),
        }
    );

    // 7. Divergent bytes at an occupied confirmed key fail closed without overwriting.
    let err = provider.put_immutable(&key, payload_b).unwrap_err();
    assert!(matches!(err, ProviderError::OccupiedKeyConflict { .. }));
    assert_eq!(provider.get(&key).unwrap(), payload_a);
}

#[test]
fn delayed_failed_repeated_and_reordered_confirmation_semantics() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-confirm-01");
    let (rep, local_blobs) = build_multi_book_library(writer_a());

    let plan = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    assert!(!plan.blobs_to_upload.is_empty());
    assert!(!plan.chunks_to_upload.is_empty());

    // Queue a transient put failure on the first chunk to verify dependency
    // staging blocks manifest staging until all dependencies succeed.
    let failing_chunk_key = plan.chunks_to_upload[0].key.clone();
    provider.fail_next_put(failing_chunk_key.clone(), "simulated offline write");

    let mut session = PublicationSession::new(plan.clone());
    let progress = session.stage_pending(&mut provider).unwrap();
    assert_eq!(progress.status, PublishStatus::NeedsRetry);
    assert_eq!(progress.manifest_state, ObjectUploadState::NotStarted);
    assert_eq!(
        provider
            .confirmation_status(&plan.manifest_object.key)
            .unwrap(),
        ConfirmationStatus::Missing,
        "manifest must not be staged while a dependency failed to stage"
    );

    // Retry staging: already-staged blobs/chunks are idempotent, failed chunk
    // succeeds, and manifest now stages locally (still NOT confirmed).
    // First, polling BEFORE retrying must keep reporting NeedsRetry (never StagedPendingConfirmation!).
    let polled_before_retry = session.poll_confirmation(&provider).unwrap();
    assert_eq!(
        polled_before_retry.status,
        PublishStatus::NeedsRetry,
        "polling while a dependency and manifest are unstaged must keep reporting NeedsRetry"
    );
    assert_eq!(
        polled_before_retry.manifest_state,
        ObjectUploadState::NotStarted
    );

    // Resuming from a fresh PublicationSession on a partially-staged provider must also report NeedsRetry!
    let mut resumed_partial = PublicationSession::new(plan.clone());
    let resumed_partial_progress = resumed_partial.poll_confirmation(&provider).unwrap();
    assert_eq!(resumed_partial_progress.status, PublishStatus::NeedsRetry);

    let progress = session.stage_pending(&mut provider).unwrap();
    assert_eq!(progress.status, PublishStatus::StagedPendingConfirmation);
    assert_eq!(progress.confirmed_objects, 0);
    assert!(matches!(
        progress.manifest_state,
        ObjectUploadState::Staged { .. }
    ));

    // Delayed confirmation: polling before provider confirms keeps session unconfirmed.
    let progress = session.poll_confirmation(&provider).unwrap();
    assert_eq!(progress.status, PublishStatus::StagedPendingConfirmation);
    assert_eq!(progress.confirmed_objects, 0);

    // Reordered confirmation: confirm the MANIFEST first, before chunks and blobs!
    let manifest_key = plan.manifest_object.key.clone();
    assert_eq!(
        provider.confirm_key(&manifest_key).unwrap(),
        ConfirmAction::Confirmed
    );
    // Repeated confirmation of manifest is idempotent.
    assert_eq!(
        provider.confirm_key(&manifest_key).unwrap(),
        ConfirmAction::RepeatedConfirmation
    );

    let progress = session.poll_confirmation(&provider).unwrap();
    assert_eq!(
        progress.status,
        PublishStatus::StagedPendingConfirmation,
        "confirming manifest alone must NEVER mark generation confirmed while deps remain staged"
    );
    assert_eq!(progress.manifest_state, ObjectUploadState::Confirmed);
    assert_eq!(progress.confirmed_objects, 1);

    // Failed remote confirmation on one blob -> session reports NeedsRetry.
    let failing_blob_key = plan.blobs_to_upload[0].key.clone();
    provider
        .fail_staged(&failing_blob_key, "quota temporarily exceeded")
        .unwrap();
    let progress = session.poll_confirmation(&provider).unwrap();
    assert_eq!(progress.status, PublishStatus::NeedsRetry);
    assert_eq!(progress.failed_objects, 1);

    // Confirm all other pending chunks and blobs while the failed blob is still unretried.
    provider.confirm_all_staged().unwrap();
    let progress = session.poll_confirmation(&provider).unwrap();
    assert_eq!(progress.status, PublishStatus::NeedsRetry);
    assert_eq!(progress.confirmed_objects, progress.total_objects - 1);

    // Re-stage only the failed blob with identical bytes -> staged again, then confirmed.
    let progress = session.stage_pending(&mut provider).unwrap();
    assert_eq!(progress.status, PublishStatus::StagedPendingConfirmation);
    assert_eq!(
        provider.confirm_key(&failing_blob_key).unwrap(),
        ConfirmAction::Confirmed
    );
    // Deliver a repeated confirmation on the blob too.
    assert_eq!(
        provider.confirm_key(&failing_blob_key).unwrap(),
        ConfirmAction::RepeatedConfirmation
    );

    // Only now that manifest + EVERY blob + EVERY chunk are confirmed does the session confirm.
    let progress = session.poll_confirmation(&provider).unwrap();
    assert_eq!(progress.status, PublishStatus::Confirmed);
    assert_eq!(progress.confirmed_objects, progress.total_objects);

    // Simulated restart resuming observation on the identical plan sees Confirmed immediately,
    // and re-running stage_pending uploads zero fresh bytes (idempotent AlreadyConfirmed).
    provider.clear_ops();
    let mut resumed = PublicationSession::new(plan);
    let resumed_progress = resumed.poll_confirmation(&provider).unwrap();
    assert_eq!(resumed_progress.status, PublishStatus::Confirmed);
    let restaged = resumed.stage_pending(&mut provider).unwrap();
    assert_eq!(restaged.status, PublishStatus::Confirmed);
    assert_eq!(provider.newly_staged_bytes(), 0);
}

#[test]
fn page_turn_reuses_all_unchanged_book_cover_chat_and_catalog_objects() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-pageturn-01");
    let (mut rep, local_blobs) = build_multi_book_library(writer_a());

    // Generation 1: publish full library.
    let plan1 = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let mut s1 = PublicationSession::new(plan1.clone());
    s1.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        s1.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    let known_remote_blobs: BTreeMap<Sha256Digest, u64> = plan1
        .manifest
        .blobs
        .iter()
        .map(|b| (b.digest.clone(), b.byte_length))
        .collect();

    // Perform a single page turn on book-dune.
    assert!(rep
        .relocate_reading_state(
            "book-dune",
            28,
            Some("epubcfi(/6/4!/4/8/1:0)".to_string()),
        )
        .unwrap());

    provider.clear_ops();

    // Generation 2: plan and execute against the simulated provider.
    let plan2 = plan_publication(
        &library,
        writer_a(),
        2,
        rep.state(),
        Some(&plan1.manifest),
        &known_remote_blobs,
        &local_blobs,
    )
    .unwrap();

    // Exact reuse assertions:
    // - ZERO blobs uploaded; all 3 blobs (EPUB, JPEG cover, PDF) reused.
    assert!(plan2.blobs_to_upload.is_empty());
    assert_eq!(plan2.reused_blobs.len(), 3);
    // - ONLY the reading_state chunk is uploaded; catalog, annotations, and
    //   both per-book chat chunks (4 chunks total) are reused unchanged!
    assert_eq!(plan2.chunks_to_upload.len(), 1);
    assert_eq!(
        plan2.chunks_to_upload[0].key,
        plan2.manifest.chunks.reading_state.as_ref().unwrap().object_key
    );
    assert_eq!(plan2.reused_chunks.len(), 4);
    assert_eq!(plan2.manifest.chunks.catalog, plan1.manifest.chunks.catalog);
    assert_eq!(
        plan2.manifest.chunks.annotations,
        plan1.manifest.chunks.annotations
    );
    assert_eq!(
        plan2.manifest.chunks.chat_histories,
        plan1.manifest.chunks.chat_histories
    );
    assert_eq!(plan2.total_upload_objects(), 2);

    let mut s2 = PublicationSession::new(plan2.clone());
    s2.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        s2.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    // Provider ops prove ONLY the new reading_state chunk and gen-2 manifest were staged!
    let staged_keys = provider.newly_staged_keys();
    assert_eq!(staged_keys.len(), 2);
    assert_eq!(staged_keys[0], plan2.chunks_to_upload[0].key);
    assert_eq!(staged_keys[1], plan2.manifest_object.key);

    // Reconstruct latest complete generation and verify full library + new page.
    let scan = reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap();
    let gen2 = scan.selected.expect("gen 2 reconstructed");
    assert_eq!(gen2.manifest.generation, 2);
    assert_eq!(gen2.state, *rep.state());
    assert_eq!(
        gen2.state.project().reading_states["book-dune"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        28
    );
}

#[test]
fn published_remote_book_awaiting_local_download_does_not_block_unrelated_edit() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-remote-pending-01");

    // Writer A publishes a remote book ("book-remote") with EPUB + cover blobs.
    let (remote_epub_ref, remote_epub_digest, remote_epub_bytes) =
        make_blob(b"PK\x03\x04remote-only-epub-payload", "application/epub+zip");
    let (remote_cover_ref, remote_cover_digest, remote_cover_bytes) =
        make_blob(b"\x89PNG\r\n\x1a\nremote-only-cover", "image/png");
    let mut blobs_a = BTreeMap::new();
    blobs_a.insert(remote_epub_digest.clone(), remote_epub_bytes);
    blobs_a.insert(remote_cover_digest.clone(), remote_cover_bytes);

    let mut rep_a = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
    rep_a
        .create_book(
            "book-remote".to_string(),
            BookFormat::Epub,
            remote_epub_ref,
            Some(remote_cover_ref),
            1_700_000_010_000,
            "Remote Book".to_string(),
            "Peer Author".to_string(),
            None,
            None,
            Some(
                ReadingPosition::new(ReadingStatus::Unread, 0, None).unwrap(),
            ),
        )
        .unwrap();

    let plan_a1 = plan_publication(
        &library,
        writer_a(),
        1,
        rep_a.state(),
        None,
        &BTreeMap::new(),
        &blobs_a,
    )
    .unwrap();
    let mut sa1 = PublicationSession::new(plan_a1.clone());
    sa1.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        sa1.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    // Writer B starts with its own local book ("book-local") and merges Writer A's
    // reconstructed state, WITHOUT downloading book-remote's blobs locally!
    let (local_epub_ref, local_epub_digest, local_epub_bytes) =
        make_blob(b"PK\x03\x04local-book-b-payload", "application/epub+zip");
    let mut blobs_b = BTreeMap::new();
    blobs_b.insert(local_epub_digest.clone(), local_epub_bytes);
    assert!(!blobs_b.contains_key(&remote_epub_digest));
    assert!(!blobs_b.contains_key(&remote_cover_digest));

    let mut rep_b = Replica::new(writer_b(), 0, ReplicaState::new()).unwrap();
    rep_b
        .create_book(
            "book-local".to_string(),
            BookFormat::Epub,
            local_epub_ref,
            None,
            1_700_000_011_000,
            "Local Book".to_string(),
            "Local Author".to_string(),
            None,
            None,
            Some(
                ReadingPosition::new(
                    ReadingStatus::Reading,
                    15,
                    Some("epubcfi(/6/2!/4/2)".to_string()),
                )
                .unwrap(),
            ),
        )
        .unwrap();

    // Writer B reconstructs Writer A's manifest and learns which blobs are remotely confirmed.
    let scan_a = reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap();
    let gen_a1 = scan_a.selected.unwrap();
    let mut known_remote_blobs_for_b = BTreeMap::new();
    for blob in &gen_a1.manifest.blobs {
        // Confirm remote blob metadata via provider.head without downloading bytes!
        let meta = provider.head(&blob.object_key).unwrap().expect("remote blob confirmed");
        assert_eq!(meta.digest, blob.digest);
        assert_eq!(meta.byte_length, blob.byte_length);
        known_remote_blobs_for_b.insert(blob.digest.clone(), blob.byte_length);
    }

    rep_b.merge_from(&gen_a1.state).unwrap();

    // Now make an unrelated edit on Writer B's local book while book-remote is still undownloaded.
    assert!(rep_b
        .relocate_reading_state(
            "book-local",
            33,
            Some("epubcfi(/6/6!/4/4)".to_string()),
        )
        .unwrap());
    rep_b
        .create_highlight(
            "hl-local-1".to_string(),
            "book-local".to_string(),
            "epubcfi(/6/6!/4/4/1:0,/4/4/1:12)".to_string(),
            Some("Unrelated note".to_string()),
            "green".to_string(),
            Some("Published while remote book awaits download".to_string()),
            Some(1_700_000_012_000),
        )
        .unwrap();

    provider.clear_ops();

    // Writer B plans and publishes cleanly WITHOUT local bytes for book-remote!
    let plan_b1 = plan_publication(
        &library,
        writer_b(),
        1,
        rep_b.state(),
        None,
        &known_remote_blobs_for_b,
        &blobs_b,
    )
    .unwrap();

    // Writer B uploads ONLY its own local book blob, NOT book-remote's blobs.
    assert_eq!(plan_b1.blobs_to_upload.len(), 1);
    assert_eq!(plan_b1.blobs_to_upload[0].meta.digest, local_epub_digest);
    assert_eq!(plan_b1.reused_blobs.len(), 2);
    // Yet Writer B's full-view manifest still references all 3 live blobs!
    assert_eq!(plan_b1.manifest.blobs.len(), 3);

    let mut sb1 = PublicationSession::new(plan_b1.clone());
    sb1.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        sb1.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    // Every staged blob key was ONLY local_epub_digest (never remote_epub or remote_cover).
    let uploaded_blob_keys: Vec<_> = provider
        .newly_staged_keys()
        .into_iter()
        .filter(|k| matches!(k, ObjectKey::Blob { .. }))
        .collect();
    assert_eq!(
        uploaded_blob_keys,
        vec![ObjectKey::blob(library.clone(), local_epub_digest)]
    );

    // A third reader C reconstructing Writer B sees BOTH book-remote and the unrelated edit!
    let (merged_view, scans) = reconstruct_library_view(&provider, &library).unwrap();
    assert_eq!(scans.len(), 2);
    let proj = merged_view.project();
    assert!(proj.books.contains_key("book-remote"));
    assert!(proj.books.contains_key("book-local"));
    assert_eq!(
        proj.reading_states["book-local"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        33
    );
    assert_eq!(
        proj.highlights["hl-local-1"].note.as_deref(),
        Some("Published while remote book awaits download")
    );
    // All 3 blobs referenced by the merged view are verified present on provider.
    for blob_ref in &plan_b1.manifest.blobs {
        let raw = provider.get(&blob_ref.object_key).unwrap();
        verify_blob_bytes(&library, blob_ref, &blob_ref.object_key, &raw).unwrap();
    }
}

#[test]
fn deleted_book_preserves_history_even_when_never_uploaded_blob_is_gone() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-deleted-blob-01");

    let (ephemeral_ref, ephemeral_digest, _never_uploaded_bytes) = make_blob(
        b"PK\x03\x04ephemeral-import-deleted-before-upload",
        "application/epub+zip",
    );
    let (kept_ref, kept_digest, kept_bytes) =
        make_blob(b"PK\x03\x04surviving-book-bytes", "application/epub+zip");

    let mut rep = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "book-ephemeral".to_string(),
        BookFormat::Epub,
        ephemeral_ref,
        None,
        1_700_000_020_000,
        "Ephemeral".to_string(),
        "Temp Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();
    rep.create_book(
        "book-kept".to_string(),
        BookFormat::Epub,
        kept_ref,
        None,
        1_700_000_021_000,
        "Kept Book".to_string(),
        "Real Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();

    // Delete book-ephemeral BEFORE ever uploading its blob, and drop its local bytes!
    assert!(rep.delete_book("book-ephemeral").unwrap());
    let mut local_blobs = BTreeMap::new();
    local_blobs.insert(kept_digest.clone(), kept_bytes);
    assert!(!local_blobs.contains_key(&ephemeral_digest));

    // Planning succeeds without ephemeral_digest in local_blobs OR known_remote_blobs!
    let plan = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    assert_eq!(plan.manifest.blobs.len(), 1);
    assert_eq!(plan.manifest.blobs[0].digest, kept_digest);

    let mut session = PublicationSession::new(plan);
    session.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        session.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    // Reconstructed state still retains the deleted book record & deletion marker!
    let scan = reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap();
    let reconstructed = scan.selected.unwrap();
    assert_eq!(reconstructed.state, *rep.state());
    assert!(reconstructed.state.books.contains_key("book-ephemeral"));
    let proj = reconstructed.state.project();
    assert!(!proj.books.contains_key("book-ephemeral"));
    assert!(proj.books.contains_key("book-kept"));
}

#[test]
fn missing_local_blob_for_unconfirmed_live_book_fails_closed() {
    let library = lib_id("lib-missing-blob-01");
    let (epub_ref, digest, _) = make_blob(b"PK\x03\x04missing-bytes", "application/epub+zip");

    let mut rep = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "book-1".to_string(),
        BookFormat::Epub,
        epub_ref,
        None,
        1_700_000_030_000,
        "Missing Local".to_string(),
        "Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();

    let err = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        PublishError::MissingLocalBlob {
            digest: digest.as_prefixed_str(),
            byte_length: 17,
        }
    );
}

#[test]
fn partial_visibility_keeps_prior_complete_generation_until_newer_chunk_appears() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-partial-vis-01");
    let (mut rep, local_blobs) = build_multi_book_library(writer_a());

    // Publish and confirm Gen 1.
    let plan1 = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let mut s1 = PublicationSession::new(plan1.clone());
    s1.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        s1.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    let known_blobs: BTreeMap<Sha256Digest, u64> = plan1
        .manifest
        .blobs
        .iter()
        .map(|b| (b.digest.clone(), b.byte_length))
        .collect();

    // Advance state and publish Gen 2.
    rep.relocate_reading_state("book-dune", 60, Some("epubcfi(/6/12!/4/2)".to_string()))
        .unwrap();
    let plan2 = plan_publication(
        &library,
        writer_a(),
        2,
        rep.state(),
        Some(&plan1.manifest),
        &known_blobs,
        &local_blobs,
    )
    .unwrap();
    let mut s2 = PublicationSession::new(plan2.clone());
    s2.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        s2.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    // Hide Gen 2's reading_state chunk to simulate partial visibility (manifest 2
    // is visible in listing, but its new reading_state chunk is not visible yet).
    let hidden_chunk = plan2.chunks_to_upload[0].key.clone();
    provider.hide_key(hidden_chunk.clone());

    let scan = reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap();
    assert_eq!(scan.skipped_incomplete.len(), 1);
    assert_eq!(scan.skipped_incomplete[0].0, plan2.manifest_object.key);
    let selected = scan.selected.expect("falls back to verified gen 1");
    assert_eq!(selected.manifest.generation, 1);
    assert_eq!(
        selected.state.project().reading_states["book-dune"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        25
    );

    // Reveal the missing chunk -> Gen 2 is immediately selected and verified!
    assert!(provider.reveal_key(&hidden_chunk));
    let scan_after =
        reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap();
    assert!(scan_after.skipped_incomplete.is_empty());
    let selected_after = scan_after.selected.expect("gen 2 now complete");
    assert_eq!(selected_after.manifest.generation, 2);
    assert_eq!(
        selected_after.state.project().reading_states["book-dune"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        60
    );
}

#[test]
fn competing_generation_at_same_number_fails_closed_immediately_and_on_concurrent_race() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-compete-01");

    // Two cloned replicas sharing the same writer_id both try to publish generation 1
    // with divergent edits.
    let (mut clone_1, local_blobs) = build_multi_book_library(writer_a());
    let mut clone_2 = clone_1.clone();
    clone_1
        .relocate_reading_state("book-dune", 40, Some("epubcfi(/6/8!/4/2)".to_string()))
        .unwrap();
    clone_2
        .relocate_reading_state("book-dune", 55, Some("epubcfi(/6/10!/4/2)".to_string()))
        .unwrap();

    let plan_1 = plan_publication(
        &library,
        writer_a(),
        1,
        clone_1.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let plan_2 = plan_publication(
        &library,
        writer_a(),
        1,
        clone_2.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    assert_eq!(plan_1.manifest_object.key, plan_2.manifest_object.key);
    assert_ne!(plan_1.manifest_object.bytes, plan_2.manifest_object.bytes);

    // Case A: Clone 1 confirms first; Clone 2's stage_pending fails closed with GenerationConflict.
    let mut s1 = PublicationSession::new(plan_1.clone());
    s1.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();
    assert_eq!(
        s1.poll_confirmation(&provider).unwrap().status,
        PublishStatus::Confirmed
    );

    let mut s2 = PublicationSession::new(plan_2.clone());
    let err = s2.stage_pending(&mut provider).unwrap_err();
    assert!(matches!(err, PublishError::GenerationConflict { .. }));
    assert_eq!(s2.progress().status, PublishStatus::GenerationConflict);
    // Clone 1's immutable manifest remains intact!
    assert_eq!(
        provider.get(&plan_1.manifest_object.key).unwrap(),
        plan_1.manifest_object.bytes
    );

    // Case B: Concurrent staging race on generation 2 — local clone stages gen 2
    // before remote clone injects divergent gen 2 directly into remote confirmed store.
    let mut provider_race = SimulatedProvider::new();
    let encoded_local_g2 = encode_writer_generation(&library, writer_a(), 2, clone_1.state()).unwrap();
    let encoded_remote_g2 =
        encode_writer_generation(&library, writer_a(), 2, clone_2.state()).unwrap();

    let mut known_blobs = BTreeMap::new();
    for b in &plan_1.manifest.blobs {
        known_blobs.insert(b.digest.clone(), b.byte_length);
    }
    let race_plan = plan_publication(
        &library,
        writer_a(),
        2,
        clone_1.state(),
        Some(&plan_1.manifest),
        &known_blobs,
        &local_blobs,
    )
    .unwrap();
    let mut s_race = PublicationSession::new(race_plan);
    s_race.stage_pending(&mut provider_race).unwrap();

    // Competing clone confirms divergent manifest at generation 2 remotely.
    provider_race
        .inject_remote_object(
            encoded_remote_g2.manifest_key.clone(),
            encoded_remote_g2.manifest_bytes.clone(),
        )
        .unwrap();

    // Confirming our staged gen-2 manifest fails closed with OccupiedKeyConflict,
    // and polling detects GenerationConflict without overwriting remote gen 2!
    let confirm_err = provider_race
        .confirm_key(&encoded_local_g2.manifest_key)
        .unwrap_err();
    assert!(matches!(
        confirm_err,
        ProviderError::OccupiedKeyConflict { .. }
    ));
    let poll_err = s_race.poll_confirmation(&provider_race).unwrap_err();
    assert!(matches!(poll_err, PublishError::GenerationConflict { .. }));
    assert_eq!(s_race.progress().status, PublishStatus::GenerationConflict);
    assert_eq!(
        provider_race.get(&encoded_remote_g2.manifest_key).unwrap(),
        encoded_remote_g2.manifest_bytes
    );
}

#[test]
fn unsupported_version_or_protection_mode_fails_closed_without_downgrading() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-version-01");
    let (rep, local_blobs) = build_multi_book_library(writer_a());

    // Confirm valid v2 generation 1 first.
    let plan1 = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let mut s1 = PublicationSession::new(plan1);
    s1.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();

    // Inject a newer generation 2 carrying format_version = 3 with future fields.
    let gen2_key = ObjectKey::manifest(library.clone(), writer_a(), 2).unwrap();
    let future_manifest = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":3,"future_cipher_suite":"xchacha20","generation":2,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{}"}}"#,
        library.as_str(),
        writer_a()
    );
    provider
        .inject_remote_object(gen2_key, future_manifest.into_bytes())
        .unwrap();

    // Reader MUST fail closed with UnsupportedFormatVersion rather than silently downgrading to gen 1!
    let err = reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap_err();
    assert!(matches!(
        err,
        ReconstructError::Format(FormatError::UnsupportedFormatVersion { version: 3 })
    ));

    // Also test unsupported protection mode at generation 3.
    let gen3_key = ObjectKey::manifest(library.clone(), writer_a(), 3).unwrap();
    let encrypted_manifest = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":2,"generation":3,"key_slot":"k1","library_id":"{}","protection_mode":"e2ee_v1","writer_id":"{}"}}"#,
        library.as_str(),
        writer_a()
    );
    provider
        .inject_remote_object(gen3_key, encrypted_manifest.into_bytes())
        .unwrap();

    let err = reconstruct_latest_complete_generation(&provider, &library, writer_a()).unwrap_err();
    assert!(matches!(
        err,
        ReconstructError::Format(FormatError::UnsupportedProtectionMode { mode })
            if mode == "e2ee_v1"
    ));
}

#[test]
fn multi_writer_library_converges_across_independent_writers() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-multiwriter-01");
    let (mut rep_a, local_blobs) = build_multi_book_library(writer_a());
    let mut rep_b = Replica::new(writer_b(), 0, rep_a.state().clone()).unwrap();

    // Concurrent edits on Writer A and Writer B.
    rep_a
        .set_highlight_note("hl-1", Some("Note from Mac A".to_string()))
        .unwrap();
    rep_b
        .set_highlight_color("hl-1", "blue".to_string())
        .unwrap();
    rep_b
        .relocate_reading_state("book-dune", 72, Some("epubcfi(/6/14!/4/2)".to_string()))
        .unwrap();

    // Writer A publishes gen 1.
    let plan_a = plan_publication(
        &library,
        writer_a(),
        1,
        rep_a.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let mut sa = PublicationSession::new(plan_a.clone());
    sa.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();

    // Writer B publishes gen 1 reusing Writer A's confirmed blobs.
    let known_blobs: BTreeMap<Sha256Digest, u64> = plan_a
        .manifest
        .blobs
        .iter()
        .map(|b| (b.digest.clone(), b.byte_length))
        .collect();
    let plan_b = plan_publication(
        &library,
        writer_b(),
        1,
        rep_b.state(),
        None,
        &known_blobs,
        &BTreeMap::new(),
    )
    .unwrap();
    assert!(plan_b.blobs_to_upload.is_empty());
    let mut sb = PublicationSession::new(plan_b);
    sb.stage_pending(&mut provider).unwrap();
    provider.confirm_all_staged().unwrap();

    // Third reader C reconstructs the full library view from both writers.
    let (merged, scans) = reconstruct_library_view(&provider, &library).unwrap();
    assert_eq!(scans.len(), 2);

    // Compare against direct in-memory M2 merge in opposite order.
    let mut direct = Replica::new(writer_c(), 0, ReplicaState::new()).unwrap();
    direct.merge_from(rep_b.state()).unwrap();
    direct.merge_from(rep_a.state()).unwrap();

    assert_eq!(merged, *direct.state());
    let proj = merged.project();
    assert_eq!(proj.highlights["hl-1"].color.as_deref(), Some("blue"));
    assert_eq!(
        proj.highlights["hl-1"].note.as_deref(),
        Some("Note from Mac A")
    );
    assert_eq!(
        proj.reading_states["book-dune"]
            .projected
            .as_ref()
            .unwrap()
            .progress,
        72
    );
}

#[test]
fn generation_overflow_is_rejected_without_wrapping() {
    assert_eq!(next_generation(None).unwrap(), 1);
    assert_eq!(next_generation(Some(1)).unwrap(), 2);
    assert_eq!(next_generation(Some(MAX_WIRE_INT - 1)).unwrap(), MAX_WIRE_INT);
    assert_eq!(
        next_generation(Some(MAX_WIRE_INT)).unwrap_err(),
        FormatError::GenerationOverflow {
            current: MAX_WIRE_INT
        }
    );
    assert_eq!(
        next_generation(Some(0)).unwrap_err(),
        FormatError::NonPositiveValue {
            field: "generation"
        }
    );
}

#[test]
fn plan_publication_rejects_sqlite_database_and_wal_local_blobs_before_staging() {
    let library = lib_id("lib-sqlite-blob-reject");
    for payload in [
        b"SQLite format 3\0synthetic".to_vec(),
        [0x37, 0x7f, 0x06, 0x82, 0x00, 0x2d, 0xe2, 0x18, 0, 0, 0, 0].to_vec(),
    ] {
        let (epub_ref, digest, bytes) = make_blob(&payload, "application/epub+zip");
        let mut local_blobs = BTreeMap::new();
        local_blobs.insert(digest, bytes);

        let mut rep = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
        rep.create_book(
            "book-1".to_string(),
            BookFormat::Epub,
            epub_ref,
            None,
            1000,
            "SQLite Spoof".to_string(),
            "Author".to_string(),
            None,
            None,
            None,
        )
        .unwrap();

        let err = plan_publication(
            &library,
            writer_a(),
            1,
            rep.state(),
            None,
            &BTreeMap::new(),
            &local_blobs,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PublishError::Format(FormatError::ForbiddenDatabaseBlob { .. })
        ));
    }
}

#[test]
fn peer_confirming_identical_blob_reconciles_failed_local_stage_stably() {
    let mut provider = SimulatedProvider::new();
    let library = lib_id("lib-peer-reconcile");
    let (rep, local_blobs) = build_multi_book_library(writer_a());

    let plan = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let mut session = PublicationSession::new(plan.clone());
    assert_eq!(
        session.stage_pending(&mut provider).unwrap().status,
        PublishStatus::StagedPendingConfirmation
    );

    // Fail one shared blob locally, confirm the remaining objects, and observe NeedsRetry.
    let shared_blob = &plan.blobs_to_upload[0];
    provider
        .fail_staged(&shared_blob.key, "transient local upload failure")
        .unwrap();
    provider.confirm_all_staged().unwrap();
    let failed_progress = session.poll_confirmation(&provider).unwrap();
    assert_eq!(failed_progress.status, PublishStatus::NeedsRetry);
    assert_eq!(failed_progress.failed_objects, 1);
    assert_eq!(
        failed_progress.confirmed_objects,
        failed_progress.total_objects - 1
    );

    // Another peer now confirms identical bytes for that shared blob remotely.
    provider
        .inject_remote_object(shared_blob.key.clone(), shared_blob.bytes.clone())
        .unwrap();

    // Retry staging -> Confirmed, and repeated poll_confirmation stays stably Confirmed!
    assert_eq!(
        session.stage_pending(&mut provider).unwrap().status,
        PublishStatus::Confirmed
    );
    for _ in 0..3 {
        assert_eq!(
            session.poll_confirmation(&provider).unwrap().status,
            PublishStatus::Confirmed
        );
    }

    // Also verify when peer confirms identical bytes BEFORE the local session even polls!
    let mut provider2 = SimulatedProvider::new();
    let mut session2 = PublicationSession::new(plan.clone());
    session2.stage_pending(&mut provider2).unwrap();
    provider2
        .fail_staged(&shared_blob.key, "transient failure 2")
        .unwrap();
    provider2
        .inject_remote_object(shared_blob.key.clone(), shared_blob.bytes.clone())
        .unwrap();
    provider2.confirm_all_staged().unwrap();
    assert_eq!(
        session2.poll_confirmation(&provider2).unwrap().status,
        PublishStatus::Confirmed
    );
    assert_eq!(
        session2.poll_confirmation(&provider2).unwrap().status,
        PublishStatus::Confirmed
    );
}

#[test]
fn cross_writer_reconstruction_rejects_conflicting_blob_lengths_and_review_overflow() {
    use crate::sync::merge::{
        AuthoringPair, FieldCandidate, FieldRegister, LifecycleState, ReviewCounter, VersionVector,
        VocabMastery, VocabSchedule, VocabWordRecord,
    };

    // Case A: Writer A and Writer B are each individually valid, but assign lengths
    // 13 vs 14 to the exact same SHA-256 digest on different books.
    {
        let mut provider = SimulatedProvider::new();
        let library = lib_id("lib-cross-len");
        let shared_digest = Sha256Digest::from_bytes(b"13-byte-bytes");

        let mut rep_a = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
        rep_a
            .create_book(
                "book-a".to_string(),
                BookFormat::Epub,
                ContentRef::new(shared_digest.as_prefixed_str(), 13, "application/epub+zip")
                    .unwrap(),
                None,
                1000,
                "Book A".to_string(),
                "Author".to_string(),
                None,
                None,
                None,
            )
            .unwrap();
        let mut rep_b = Replica::new(writer_b(), 0, ReplicaState::new()).unwrap();
        rep_b
            .create_book(
                "book-b".to_string(),
                BookFormat::Epub,
                ContentRef::new(shared_digest.as_prefixed_str(), 14, "application/epub+zip")
                    .unwrap(),
                None,
                1001,
                "Book B".to_string(),
                "Author".to_string(),
                None,
                None,
                None,
            )
            .unwrap();

        for (w, st) in [(writer_a(), rep_a.state()), (writer_b(), rep_b.state())] {
            let enc = encode_writer_generation(&library, w, 1, st).unwrap();
            for chunk in &enc.chunks {
                provider
                    .inject_remote_object(chunk.chunk_ref.object_key.clone(), chunk.bytes.clone())
                    .unwrap();
            }
            provider
                .inject_remote_object(enc.manifest_key, enc.manifest_bytes)
                .unwrap();
        }

        let err = reconstruct_library_view(&provider, &library).unwrap_err();
        assert!(matches!(
            err,
            ReconstructError::Format(FormatError::ConflictingBlobLength {
                first: 13,
                second: 14,
                ..
            })
        ));
    }

    // Case B: Writer A and Writer B each have a valid vocab review total == MAX_WIRE_INT
    // (base MAX_WIRE_INT - 1 + own +1 increment), so merging overflows MAX_WIRE_INT!
    {
        let mut provider = SimulatedProvider::new();
        let library = lib_id("lib-cross-reviews");
        let a1 = AuthoringPair::new(writer_a(), 1).unwrap();

        let make_vocab_state = |inc_writer: WriterId| {
            let mut reviews = ReviewCounter::new(MAX_WIRE_INT - 1);
            reviews.writer_increments.insert(inc_writer, 1);
            let mut state = ReplicaState::new();
            state.vocab_words.insert(
                "vw-1".to_string(),
                VocabWordRecord {
                    id: "vw-1".to_string(),
                    book_id: "book-1".to_string(),
                    word: "ubiquitous".to_string(),
                    definition: "everywhere".to_string(),
                    context_sentence: None,
                    context_explanation: None,
                    cfi: None,
                    created_at: 1000,
                    lifecycle: FieldRegister::from_candidate(
                        FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new())
                            .unwrap(),
                    )
                    .unwrap(),
                    schedule: FieldRegister::from_candidate(
                        FieldCandidate::new(
                            VocabSchedule {
                                mastery: VocabMastery::Learning,
                                next_review_at: None,
                            },
                            a1,
                            VersionVector::new(),
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                    reviews,
                },
            );
            state
        };

        for (w, st) in [
            (writer_a(), make_vocab_state(writer_a())),
            (writer_b(), make_vocab_state(writer_b())),
        ] {
            let enc = encode_writer_generation(&library, w, 1, &st).unwrap();
            for chunk in &enc.chunks {
                provider
                    .inject_remote_object(chunk.chunk_ref.object_key.clone(), chunk.bytes.clone())
                    .unwrap();
            }
            provider
                .inject_remote_object(enc.manifest_key, enc.manifest_bytes)
                .unwrap();
        }

        let err = reconstruct_library_view(&provider, &library).unwrap_err();
        assert!(matches!(
            err,
            ReconstructError::Format(FormatError::IntegerOutOfBounds {
                field: "reviews.total",
                ..
            })
        ));
    }
}

#[test]
fn monotonic_generation_skip_allowed_and_non_monotonic_rejected() {
    let library = lib_id("lib-monotonic-gen");
    let (rep, local_blobs) = build_multi_book_library(writer_a());
    let plan1 = plan_publication(
        &library,
        writer_a(),
        1,
        rep.state(),
        None,
        &BTreeMap::new(),
        &local_blobs,
    )
    .unwrap();
    let known_blobs: BTreeMap<Sha256Digest, u64> = plan1
        .manifest
        .blobs
        .iter()
        .map(|b| (b.digest.clone(), b.byte_length))
        .collect();

    // Skipping an abandoned generation number (1 -> 3) is allowed!
    let plan3 = plan_publication(
        &library,
        writer_a(),
        3,
        rep.state(),
        Some(&plan1.manifest),
        &known_blobs,
        &local_blobs,
    )
    .unwrap();
    assert_eq!(plan3.manifest.generation, 3);

    // Repeating or going backwards (3 -> 3 or 3 -> 2) fails closed.
    assert!(matches!(
        plan_publication(
            &library,
            writer_a(),
            3,
            rep.state(),
            Some(&plan3.manifest),
            &known_blobs,
            &local_blobs,
        ),
        Err(PublishError::NonMonotonicGeneration {
            previous: 3,
            actual: 3
        })
    ));
}
