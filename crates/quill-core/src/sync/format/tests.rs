use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sync::merge::{
    AuthoringPair, BookFormat, BookRecord, BookmarkRecord, ChatMessageRecord, ChatRecord,
    ContentRef, FieldCandidate, FieldRegister, HighlightRecord, LifecycleState, ReadingPosition,
    ReadingStateRecord, ReadingStatus, Replica, ReplicaProjection, ReplicaState, ReviewCounter,
    VersionVector, VocabMastery, VocabSchedule, VocabWordRecord, WriterId,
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

fn make_blob(bytes: &[u8], media_type: &str) -> (ContentRef, Sha256Digest, Vec<u8>) {
    let digest = Sha256Digest::from_bytes(bytes);
    let content_ref = ContentRef::new(digest.as_prefixed_str(), bytes.len() as u64, media_type)
        .expect("valid synthetic content ref");
    (content_ref, digest, bytes.to_vec())
}

/// Assert that every JSON object at every nesting depth in `bytes` has keys in
/// strictly ascending UTF-8 byte order (matching Swift `.sortedKeys` + Rust `BTreeMap`).
fn assert_canonical_sorted_keys(bytes: &[u8]) {
    let src = std::str::from_utf8(bytes).expect("valid UTF-8");
    let mut pos = 0usize;
    check_value_key_order(src.as_bytes(), src, &mut pos);
    skip_ws(src.as_bytes(), &mut pos);
    assert_eq!(pos, src.len());
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\r' | b'\n') {
        *pos += 1;
    }
}

fn check_value_key_order(bytes: &[u8], src: &str, pos: &mut usize) {
    skip_ws(bytes, pos);
    match bytes[*pos] {
        b'{' => {
            *pos += 1;
            skip_ws(bytes, pos);
            if bytes[*pos] == b'}' {
                *pos += 1;
                return;
            }
            let mut prev_key: Option<String> = None;
            loop {
                skip_ws(bytes, pos);
                let key = parse_raw_json_string(bytes, src, pos);
                if let Some(prev) = &prev_key {
                    assert!(
                        prev.as_bytes() < key.as_bytes(),
                        "JSON object keys not strictly sorted ascending: {prev:?} >= {key:?}"
                    );
                }
                prev_key = Some(key);
                skip_ws(bytes, pos);
                assert_eq!(bytes[*pos], b':');
                *pos += 1;
                check_value_key_order(bytes, src, pos);
                skip_ws(bytes, pos);
                if bytes[*pos] == b',' {
                    *pos += 1;
                } else {
                    assert_eq!(bytes[*pos], b'}');
                    *pos += 1;
                    return;
                }
            }
        }
        b'[' => {
            *pos += 1;
            skip_ws(bytes, pos);
            if bytes[*pos] == b']' {
                *pos += 1;
                return;
            }
            loop {
                check_value_key_order(bytes, src, pos);
                skip_ws(bytes, pos);
                if bytes[*pos] == b',' {
                    *pos += 1;
                } else {
                    assert_eq!(bytes[*pos], b']');
                    *pos += 1;
                    return;
                }
            }
        }
        b'"' => {
            let _ = parse_raw_json_string(bytes, src, pos);
        }
        _ => {
            while *pos < bytes.len()
                && !matches!(bytes[*pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                *pos += 1;
            }
        }
    }
}

fn parse_raw_json_string(bytes: &[u8], src: &str, pos: &mut usize) -> String {
    let start = *pos;
    assert_eq!(bytes[*pos], b'"');
    *pos += 1;
    while *pos < bytes.len() {
        match bytes[*pos] {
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

#[test]
fn object_key_round_trip_and_strict_rejections() {
    let library = lib_id("lib-alpha-01");
    let digest = Sha256Digest::from_bytes(b"hello-quill");

    let manifest_key = ObjectKey::manifest(library.clone(), writer_a(), 42).unwrap();
    assert_eq!(
        manifest_key.as_str(),
        "v2/libraries/lib-alpha-01/writers/10000000-0000-4000-8000-000000000001/manifests/00000000000000000042.json"
    );
    assert_eq!(ObjectKey::parse(&manifest_key.as_str()).unwrap(), manifest_key);

    for kind in [
        ChunkKind::Catalog,
        ChunkKind::ReadingState,
        ChunkKind::Annotations,
        ChunkKind::ChatHistory,
        ChunkKind::OrphanChatMessages,
    ] {
        let key = ObjectKey::chunk(library.clone(), writer_a(), kind, digest.clone());
        assert_eq!(ObjectKey::parse(&key.as_str()).unwrap(), key);
        assert!(!key.as_str().contains(':'), "path keys must not contain ':'");
    }

    let blob_key = ObjectKey::blob(library.clone(), digest.clone());
    assert_eq!(ObjectKey::parse(&blob_key.as_str()).unwrap(), blob_key);

    let baseline_key = ObjectKey::migration_baseline(library.clone(), digest.clone());
    assert_eq!(
        baseline_key.as_str(),
        format!(
            "v2/libraries/lib-alpha-01/migrations/{}.json",
            digest.path_segment()
        )
    );
    assert_eq!(
        ObjectKey::parse(&baseline_key.as_str()).unwrap(),
        baseline_key
    );

    let bad_keys = [
        "v2/libraries/lib-alpha-01/migrations/sha256-0000000000000000000000000000000000000000000000000000000000000000",
        "v2/libraries/lib-alpha-01/migrations/sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA.json",
        "v2/libraries/lib-alpha-01/migrations/extra/sha256-0000000000000000000000000000000000000000000000000000000000000000.json",
        "v2/libraries/lib-alpha-01/writers/10000000-0000-4000-8000-000000000001/manifests/1.json",
        "v2/libraries/lib-alpha-01/writers/10000000-0000-4000-8000-000000000001/manifests/00000000000000000000.json",
        "v2/libraries/lib-alpha-01/writers/10000000-0000-4000-8000-000000000001/manifests/09223372036854775808.json",
        "v2/libraries/Lib-Alpha-01/blobs/sha256-0000000000000000000000000000000000000000000000000000000000000000",
        "v2/libraries/lib-alpha-01/writers/10000000-0000-4000-8000-00000000000A/manifests/00000000000000000001.json",
        "v2/libraries/lib-alpha-01/blobs/sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "v2/libraries/../blobs/sha256-0000000000000000000000000000000000000000000000000000000000000000",
        "v1/libraries/lib-alpha-01/blobs/sha256-0000000000000000000000000000000000000000000000000000000000000000",
        "v2/libraries/lib-alpha-01/blobs/sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    ];
    for raw in bad_keys {
        assert!(ObjectKey::parse(raw).is_err(), "expected rejection for {raw}");
    }
}

#[test]
fn strict_json_rejects_nested_duplicates_escaped_duplicates_floats_and_overflow() {
    let nested_dup = br#"{"a":{"x":1,"y":2,"x":3}}"#;
    assert!(matches!(
        validate_strict_json_object(nested_dup),
        Err(FormatError::DuplicateJsonKey { key, .. }) if key == "x"
    ));

    let escaped_dup = br#"{"id":"book-1","\u0069d":"book-2"}"#;
    assert!(matches!(
        validate_strict_json_object(escaped_dup),
        Err(FormatError::DuplicateJsonKey { key, .. }) if key == "id"
    ));

    assert!(matches!(
        validate_strict_json_object(br#"{"generation":1.0}"#),
        Err(FormatError::NonIntegerJsonNumber { .. })
    ));
    assert!(matches!(
        validate_strict_json_object(br#"{"generation":1e2}"#),
        Err(FormatError::NonIntegerJsonNumber { .. })
    ));
    assert!(matches!(
        validate_strict_json_object(br#"{"count":-0}"#),
        Err(FormatError::NonIntegerJsonNumber { .. })
    ));

    assert!(matches!(
        validate_strict_json_object(br#"{"generation":9223372036854775808}"#),
        Err(FormatError::IntegerOutOfBounds { .. })
    ));
    assert!(
        validate_strict_json_object(br#"{"max":9223372036854775807,"min":-9223372036854775808}"#)
            .is_ok()
    );

    assert!(matches!(
        validate_strict_json_object(b"SQLite format 3\x00\x10\x00\x01\x01"),
        Err(FormatError::MalformedJson { .. })
    ));
    assert!(matches!(
        validate_strict_json_object(&[0x7b, 0xff, 0x7d]),
        Err(FormatError::InvalidUtf8)
    ));
    assert!(matches!(
        validate_strict_json_object(br#"{"note":"\uD800"}"#),
        Err(FormatError::MalformedJson { .. })
    ));

    let mut deep = String::new();
    for _ in 0..40 {
        deep.push_str(r#"{"a":"#);
    }
    deep.push('1');
    for _ in 0..40 {
        deep.push('}');
    }
    assert!(matches!(
        validate_strict_json_object(deep.as_bytes()),
        Err(FormatError::JsonDepthExceeded { .. })
    ));
}

#[test]
fn unicode_nfc_nfd_and_exact_integers_round_trip_across_notes_annotations_and_locators() {
    let library = lib_id("lib-unicode-01");
    let nfc = "caf\u{00e9}";
    let nfd = "cafe\u{0301}";
    assert_ne!(nfc.as_bytes(), nfd.as_bytes());

    let (epub_ref, _, _) = make_blob(b"PK\x03\x04unicode-test-epub", "application/epub+zip");
    let swift_book_id = "E621E1F8-C36C-495A-93FC-0C247A3E6E5F".to_string();
    let desktop_hl_id = "550e8400-e29b-41d4-a716-446655440000".to_string();

    let mut state = ReplicaState::new();
    let a1 = AuthoringPair::new(writer_a(), MAX_WIRE_INT).unwrap();
    let b1 = AuthoringPair::new(writer_b(), MAX_WIRE_INT - 1).unwrap();

    state.books.insert(
        swift_book_id.clone(),
        BookRecord {
            id: swift_book_id.clone(),
            format: BookFormat::Epub,
            file_ref: epub_ref,
            cover_ref: None,
            created_at: i64::MIN,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            title: FieldRegister::from_candidate(
                FieldCandidate::new(
                    format!("Title {nfc} / {nfd} 日本語 📚"),
                    a1,
                    VersionVector::new(),
                )
                .unwrap(),
            )
            .unwrap(),
            author: FieldRegister::from_candidate(
                FieldCandidate::new(nfd.to_string(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            description: FieldRegister::new(),
            genre: FieldRegister::new(),
        },
    );

    state.reading_states.insert(
        swift_book_id.clone(),
        ReadingStateRecord::new(
            swift_book_id.clone(),
            FieldRegister::from_candidates(vec![
                FieldCandidate::new(
                    ReadingPosition::new(
                        ReadingStatus::Reading,
                        50,
                        Some(format!("epubcfi(/6/4[{nfc}]!/4/2)")),
                    )
                    .unwrap(),
                    a1,
                    VersionVector::new(),
                )
                .unwrap(),
                FieldCandidate::new(
                    ReadingPosition::new(
                        ReadingStatus::Reading,
                        50,
                        Some(format!("epubcfi(/6/4[{nfd}]!/4/2)")),
                    )
                    .unwrap(),
                    b1,
                    VersionVector::new(),
                )
                .unwrap(),
            ])
            .unwrap(),
        )
        .unwrap(),
    );

    state.highlights.insert(
        desktop_hl_id.clone(),
        HighlightRecord {
            id: desktop_hl_id.clone(),
            book_id: swift_book_id.clone(),
            cfi_range: format!("epubcfi(/6/4[{nfd}]!/4/2/1:0,/4/2/1:5)"),
            text_content: Some(format!("Passage {nfc} vs {nfd}")),
            created_at: Some(i64::MAX),
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            color: FieldRegister::from_candidate(
                FieldCandidate::new("yellow".to_string(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            note: FieldRegister::from_candidates(vec![
                FieldCandidate::new(Some(nfc.to_string()), a1, VersionVector::new()).unwrap(),
                FieldCandidate::new(Some(nfd.to_string()), b1, VersionVector::new()).unwrap(),
            ])
            .unwrap(),
        },
    );

    state.bookmarks.insert(
        "bm-unicode".to_string(),
        BookmarkRecord {
            id: "bm-unicode".to_string(),
            book_id: swift_book_id.clone(),
            cfi: format!("pdf:v1:p1:10,20,30,40:{nfd}"),
            created_at: i64::MAX,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            label: FieldRegister::from_candidate(
                FieldCandidate::new(Some(nfd.to_string()), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
        },
    );

    let mut reviews = ReviewCounter::new(MAX_WIRE_INT - 3);
    reviews.writer_increments.insert(writer_a(), 1);
    reviews.writer_increments.insert(writer_b(), 2);
    state.vocab_words.insert(
        "vw-unicode".to_string(),
        VocabWordRecord {
            id: "vw-unicode".to_string(),
            book_id: swift_book_id.clone(),
            word: nfd.to_string(),
            definition: nfc.to_string(),
            context_sentence: Some(format!("{nfc} and {nfd}")),
            context_explanation: None,
            cfi: Some(format!("epubcfi(/6/4[{nfd}])")),
            created_at: i64::MIN,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            schedule: FieldRegister::from_candidate(
                FieldCandidate::new(
                    VocabSchedule {
                        mastery: VocabMastery::Mastered,
                        next_review_at: Some(i64::MAX),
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

    state.collections.insert(
        "col-bounds".to_string(),
        crate::sync::merge::CollectionRecord {
            id: "col-bounds".to_string(),
            created_at: 0,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            name: FieldRegister::from_candidate(
                FieldCandidate::new(nfc.to_string(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            sort_order: FieldRegister::from_candidate(
                FieldCandidate::new(i32::MIN, a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
        },
    );

    state.chats.insert(
        "chat-bounds".to_string(),
        ChatRecord {
            id: "chat-bounds".to_string(),
            book_id: swift_book_id.clone(),
            model: Some("gpt-5".to_string()),
            metadata: None,
            created_at: 0,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            title: FieldRegister::from_candidate(
                FieldCandidate::new(nfd.to_string(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            pinned: FieldRegister::from_candidate(
                FieldCandidate::new(true, a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
        },
    );
    state.chat_messages.insert(
        "msg-bounds".to_string(),
        ChatMessageRecord {
            id: "msg-bounds".to_string(),
            chat_id: "chat-bounds".to_string(),
            role: "user".to_string(),
            content: format!("{nfc} != {nfd}"),
            context: Some(nfd.to_string()),
            metadata: None,
            order: MAX_WIRE_INT,
            created_at: i64::MAX,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
        },
    );

    let encoded = encode_writer_generation(&library, writer_a(), MAX_WIRE_INT, &state).unwrap();
    assert_canonical_sorted_keys(&encoded.manifest_bytes);
    for chunk in &encoded.chunks {
        assert_canonical_sorted_keys(&chunk.bytes);
    }

    let chunk_map: BTreeMap<ObjectKey, Vec<u8>> = encoded
        .chunks
        .iter()
        .map(|c| (c.chunk_ref.object_key.clone(), c.bytes.clone()))
        .collect();
    let reconstructed = reconstruct_writer_generation(
        &library,
        Some(writer_a()),
        &encoded.manifest_key,
        &encoded.manifest_bytes,
        |k| chunk_map.get(k).cloned(),
    )
    .unwrap();

    assert_eq!(reconstructed.state, state);
    assert!(reconstructed.state.books.contains_key(&swift_book_id));
    let proj = reconstructed.state.project();
    assert!(proj.highlights[&desktop_hl_id].has_note_conflict);
    assert_eq!(proj.highlights[&desktop_hl_id].note_variants.len(), 2);
    assert_eq!(
        proj.highlights[&desktop_hl_id].note_variants[0]
            .value
            .as_deref()
            .unwrap()
            .as_bytes(),
        nfd.as_bytes()
    );
    assert_eq!(
        proj.highlights[&desktop_hl_id].note_variants[1]
            .value
            .as_deref()
            .unwrap()
            .as_bytes(),
        nfc.as_bytes()
    );
    assert!(proj.reading_states[&swift_book_id].has_conflict);
    assert_eq!(proj.vocab_words["vw-unicode"].review_count, MAX_WIRE_INT);
    assert_eq!(proj.collections["col-bounds"].sort_order, i32::MIN);
    assert_eq!(proj.chat_messages["msg-bounds"].order, MAX_WIRE_INT);
}

#[test]
fn review_count_sum_overflow_and_conflicting_blob_lengths_fail_closed() {
    let library = lib_id("lib-overflow-01");
    let a1 = AuthoringPair::new(writer_a(), 1).unwrap();

    // 1. ReviewCounter sum exceeding MAX_WIRE_INT fails closed on encode and decode.
    let mut state = ReplicaState::new();
    let mut reviews = ReviewCounter::new(MAX_WIRE_INT);
    reviews.writer_increments.insert(writer_a(), 1);
    state.vocab_words.insert(
        "vw-over".to_string(),
        VocabWordRecord {
            id: "vw-over".to_string(),
            book_id: "book-1".to_string(),
            word: "overflow".to_string(),
            definition: "exceeds i64::MAX".to_string(),
            context_sentence: None,
            context_explanation: None,
            cfi: None,
            created_at: 1000,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), a1, VersionVector::new()).unwrap(),
            )
            .unwrap(),
            schedule: FieldRegister::from_candidate(
                FieldCandidate::new(
                    VocabSchedule {
                        mastery: VocabMastery::New,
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
    assert!(matches!(
        encode_writer_generation(&library, writer_a(), 1, &state),
        Err(FormatError::IntegerOutOfBounds {
            field: "reviews.total",
            ..
        })
    ));

    let bad_ann_bytes = serde_json::to_vec(&serde_json::json!({
        "bookmarks": {},
        "chunk_kind": "annotations",
        "format_version": 2,
        "highlights": {},
        "library_id": library.as_str(),
        "protection_mode": "unencrypted_test_draft",
        "vocab_words": {
            "vw-over": {
                "book_id": "book-1",
                "cfi": null,
                "context_explanation": null,
                "context_sentence": null,
                "created_at": 1000,
                "definition": "overflow",
                "id": "vw-over",
                "lifecycle": { "candidates": [{ "author": { "counter": 1, "writer": writer_a().to_string() }, "supersedes": {}, "value": { "kind": "alive", "suppressed_fields": {} } }] },
                "reviews": { "base_count": MAX_WIRE_INT, "writer_increments": { writer_a().to_string(): 1 } },
                "schedule": { "candidates": [{ "author": { "counter": 2, "writer": writer_a().to_string() }, "supersedes": {}, "value": { "mastery": "new", "next_review_at": null } }] },
                "word": "overflow"
            }
        },
        "writer_id": writer_a().to_string(),
    }))
    .unwrap();
    let bad_ann_digest = Sha256Digest::from_bytes(&bad_ann_bytes);
    let bad_ann_ref = ChunkRef {
        object_key: ObjectKey::chunk(
            library.clone(),
            writer_a(),
            ChunkKind::Annotations,
            bad_ann_digest.clone(),
        ),
        digest: bad_ann_digest,
        byte_length: bad_ann_bytes.len() as u64,
    };
    assert!(matches!(
        decode_annotations_chunk(&library, writer_a(), &bad_ann_ref, &bad_ann_bytes),
        Err(FormatError::IntegerOutOfBounds {
            field: "reviews.total",
            ..
        })
    ));

    // 2. Two books declaring the same digest with conflicting byte lengths fail closed.
    let (ref1, digest1, _) = make_blob(b"PK\x03\x04same-digest-bytes", "application/epub+zip");
    let ref2 = ContentRef::new(digest1.as_prefixed_str(), 9999, "application/epub+zip").unwrap();
    let mut rep = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "b1".to_string(),
        BookFormat::Epub,
        ref1,
        None,
        1000,
        "A".to_string(),
        "Auth".to_string(),
        None,
        None,
        None,
    )
    .unwrap();
    rep.create_book(
        "b2".to_string(),
        BookFormat::Epub,
        ref2,
        None,
        1001,
        "B".to_string(),
        "Auth".to_string(),
        None,
        None,
        None,
    )
    .unwrap();
    assert!(matches!(
        encode_writer_generation(&library, writer_a(), 1, rep.state()),
        Err(FormatError::ConflictingBlobLength { .. })
    ));
}

#[test]
fn unsorted_superseded_duplicate_candidates_and_empty_chunks_fail_closed() {
    let library = lib_id("lib-wire-strict-01");
    let wa = writer_a().to_string();
    let wb = writer_b().to_string();

    let check_rs_err = |json: serde_json::Value| {
        let bytes = serde_json::to_vec(&json).unwrap();
        let digest = Sha256Digest::from_bytes(&bytes);
        let chunk_ref = ChunkRef {
            object_key: ObjectKey::chunk(
                library.clone(),
                writer_a(),
                ChunkKind::ReadingState,
                digest.clone(),
            ),
            digest,
            byte_length: bytes.len() as u64,
        };
        decode_reading_state_chunk(&library, writer_a(), &chunk_ref, &bytes).unwrap_err()
    };

    // Empty chunk payload rejected
    assert!(matches!(
        check_rs_err(serde_json::json!({
            "chunk_kind": "reading_state",
            "format_version": 2,
            "library_id": library.as_str(),
            "protection_mode": "unencrypted_test_draft",
            "reading_states": {},
            "writer_id": wa,
        })),
        FormatError::EmptyChunkPayload {
            chunk_kind: ChunkKind::ReadingState,
            ..
        }
    ));

    // Unsorted candidates (writer_a < writer_b, so ascending order fails)
    assert!(matches!(
        check_rs_err(serde_json::json!({
            "chunk_kind": "reading_state",
            "format_version": 2,
            "library_id": library.as_str(),
            "protection_mode": "unencrypted_test_draft",
            "reading_states": {
                "book-1": {
                    "book_id": "book-1",
                    "position": {
                        "candidates": [
                            { "author": { "counter": 1, "writer": wa }, "supersedes": {}, "value": { "locator": null, "progress": 10, "status": "reading" } },
                            { "author": { "counter": 1, "writer": wb }, "supersedes": {}, "value": { "locator": null, "progress": 20, "status": "reading" } }
                        ]
                    }
                }
            },
            "writer_id": wa,
        })),
        FormatError::UnsortedCandidates { .. }
    ));

    // Duplicate authoring pair in wire register fails closed
    assert!(matches!(
        check_rs_err(serde_json::json!({
            "chunk_kind": "reading_state",
            "format_version": 2,
            "library_id": library.as_str(),
            "protection_mode": "unencrypted_test_draft",
            "reading_states": {
                "book-1": {
                    "book_id": "book-1",
                    "position": {
                        "candidates": [
                            { "author": { "counter": 1, "writer": wa }, "supersedes": {}, "value": { "locator": null, "progress": 10, "status": "reading" } },
                            { "author": { "counter": 1, "writer": wa }, "supersedes": {}, "value": { "locator": null, "progress": 10, "status": "reading" } }
                        ]
                    }
                }
            },
            "writer_id": wa,
        })),
        FormatError::DuplicateAuthoringPair { .. }
    ));

    // Superseded candidate remaining on wire fails closed
    assert!(matches!(
        check_rs_err(serde_json::json!({
            "chunk_kind": "reading_state",
            "format_version": 2,
            "library_id": library.as_str(),
            "protection_mode": "unencrypted_test_draft",
            "reading_states": {
                "book-1": {
                    "book_id": "book-1",
                    "position": {
                        "candidates": [
                            { "author": { "counter": 2, "writer": wa }, "supersedes": { wa.clone(): 1 }, "value": { "locator": null, "progress": 20, "status": "reading" } },
                            { "author": { "counter": 1, "writer": wa }, "supersedes": {}, "value": { "locator": null, "progress": 10, "status": "reading" } }
                        ]
                    }
                }
            },
            "writer_id": wa,
        })),
        FormatError::SupersededWireCandidate { .. }
    ));
}

#[test]
fn all_28_m2a_and_m2b_fixture_states_round_trip_losslessly_through_v2_format() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixtures_root = manifest_dir.join("src/sync/fixtures");
    let library = lib_id("lib-m2-roundtrip");

    let mut count = 0usize;
    for subdir in ["m2a", "m2b"] {
        let dir = fixtures_root.join(subdir);
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        entries.sort();
        for path in entries {
            let raw = fs::read_to_string(&path).unwrap();
            let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let expected_state_val = &doc["expected"]["state"];
            let mut state: ReplicaState = serde_json::from_value(expected_state_val.clone())
                .unwrap_or_else(|e| panic!("failed to parse M2 fixture {}: {e}", path.display()));

            if !state.books.is_empty() {
                assert!(
                    matches!(
                        encode_writer_generation(&library, writer_a(), 1, &state),
                        Err(FormatError::InvalidDigest { .. })
                    ),
                    "non-canonical M2 placeholder digest must fail closed on v2 encode"
                );
                for book in state.books.values_mut() {
                    let file_bytes = format!("synthetic-m2-blob:{}", book.file_ref.digest);
                    let digest = Sha256Digest::from_bytes(file_bytes.as_bytes());
                    book.file_ref.digest = digest.as_prefixed_str();
                    book.file_ref.byte_length = file_bytes.len() as u64;
                    if let Some(cover) = &mut book.cover_ref {
                        let cover_bytes = format!("synthetic-m2-cover:{}", cover.digest);
                        let cover_digest = Sha256Digest::from_bytes(cover_bytes.as_bytes());
                        cover.digest = cover_digest.as_prefixed_str();
                        cover.byte_length = cover_bytes.len() as u64;
                    }
                }
            }
            state.normalize().unwrap();

            let encoded = encode_writer_generation(&library, writer_a(), 1, &state)
                .unwrap_or_else(|e| panic!("encode failed for {}: {e}", path.display()));
            assert_canonical_sorted_keys(&encoded.manifest_bytes);
            for chunk in &encoded.chunks {
                assert_canonical_sorted_keys(&chunk.bytes);
            }

            let chunk_map: BTreeMap<ObjectKey, Vec<u8>> = encoded
                .chunks
                .iter()
                .map(|c| (c.chunk_ref.object_key.clone(), c.bytes.clone()))
                .collect();
            let reconstructed = reconstruct_writer_generation(
                &library,
                Some(writer_a()),
                &encoded.manifest_key,
                &encoded.manifest_bytes,
                |k| chunk_map.get(k).cloned(),
            )
            .unwrap_or_else(|e| panic!("reconstruct failed for {}: {e}", path.display()));

            assert_eq!(
                reconstructed.state,
                state,
                "lossless round-trip mismatch on {}",
                path.display()
            );
            assert_eq!(
                reconstructed.state.project(),
                state.project(),
                "projection mismatch on {}",
                path.display()
            );
            count += 1;
        }
    }
    assert_eq!(count, 28, "expected all 14 M2a + 14 M2b fixtures");
}

#[test]
fn private_or_forbidden_fields_never_appear_in_encoded_objects_and_fail_closed_on_decode() {
    let library = lib_id("lib-privacy-01");
    let (epub_ref, _, _) = make_blob(b"PK\x03\x04privacy-book", "application/epub+zip");
    let mut rep = Replica::new(writer_a(), 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "book-1".to_string(),
        BookFormat::Epub,
        epub_ref,
        None,
        1_700_000_001_000,
        "Privacy Test".to_string(),
        "Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();

    let encoded = encode_writer_generation(&library, writer_a(), 1, rep.state()).unwrap();
    let forbidden_keys = [
        "file_path",
        "cover_path",
        "pages",
        "settings",
        "installation_token",
        "account_id",
        "provider",
        "api_key",
        "oauth_token",
        "secrets",
        "device_uuid",
        "SQLite format 3",
    ];
    for bytes in std::iter::once(&encoded.manifest_bytes)
        .chain(encoded.chunks.iter().map(|c| &c.bytes))
    {
        let text = std::str::from_utf8(bytes).unwrap();
        for forbidden in forbidden_keys {
            assert!(
                !text.contains(forbidden),
                "encoded wire object must never contain {forbidden:?}"
            );
        }
    }

    let mut manifest_val: serde_json::Value =
        serde_json::from_slice(&encoded.manifest_bytes).unwrap();
    manifest_val["installation_token"] = serde_json::json!("secret-local-token");
    let tampered_manifest = serde_json::to_vec(&manifest_val).unwrap();
    assert!(matches!(
        decode_manifest(
            &library,
            Some(writer_a()),
            &encoded.manifest_key,
            &tampered_manifest
        ),
        Err(FormatError::MalformedJson { .. })
    ));

    let catalog = encoded
        .chunks
        .iter()
        .find(|c| c.kind == ChunkKind::Catalog)
        .unwrap();
    let mut cat_val: serde_json::Value = serde_json::from_slice(&catalog.bytes).unwrap();
    cat_val["books"]["book-1"]["file_path"] = serde_json::json!("/Users/alice/book.epub");
    let tampered_catalog = serde_json::to_vec(&cat_val).unwrap();
    let tampered_digest = Sha256Digest::from_bytes(&tampered_catalog);
    let tampered_ref = ChunkRef {
        object_key: ObjectKey::chunk(
            library.clone(),
            writer_a(),
            ChunkKind::Catalog,
            tampered_digest.clone(),
        ),
        digest: tampered_digest,
        byte_length: tampered_catalog.len() as u64,
    };
    assert!(matches!(
        decode_catalog_chunk(&library, writer_a(), &tampered_ref, &tampered_catalog),
        Err(FormatError::MalformedJson { .. })
    ));
}

// -----------------------------------------------------------------------------
// Checked-in versioned byte fixture verification (outside sync/fixtures/)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct FixtureObjectExpectation {
    file: String,
    object_key: String,
    byte_length: u64,
    digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FixtureGenerationExpectation {
    writer_id: String,
    generation: u64,
    manifest_key: String,
    manifest_byte_length: u64,
    manifest_digest: String,
    expected_state: ReplicaState,
    expected_projection: ReplicaProjection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PositiveFixtureCase {
    id: String,
    description: String,
    library_id: String,
    objects: Vec<FixtureObjectExpectation>,
    generations: Vec<FixtureGenerationExpectation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_merged_state: Option<ReplicaState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_merged_projection: Option<ReplicaProjection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NegativeFixtureCase {
    id: String,
    description: String,
    kind: String,
    library_id: String,
    writer_id: String,
    manifest_key: String,
    manifest_file: String,
    #[serde(default)]
    extra_objects: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob_expected_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob_expected_length: Option<u64>,
    expected_error_tag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NegativeFixturesManifest {
    cases: Vec<NegativeFixtureCase>,
}

fn format_error_tag(err: &FormatError) -> &'static str {
    match err {
        FormatError::UnsupportedFormatVersion { .. } => "unsupported_format_version",
        FormatError::UnsupportedProtectionMode { .. } => "unsupported_protection_mode",
        FormatError::ProtectionModeMismatch { .. } => "protection_mode_mismatch",
        FormatError::InvalidUtf8 => "invalid_utf8",
        FormatError::MetadataObjectTooLarge { .. } => "metadata_object_too_large",
        FormatError::JsonDepthExceeded { .. } => "json_depth_exceeded",
        FormatError::MalformedJson { .. } => "malformed_json",
        FormatError::DuplicateJsonKey { .. } => "duplicate_json_key",
        FormatError::NonIntegerJsonNumber { .. } => "non_integer_json_number",
        FormatError::IntegerOutOfBounds { .. } => "integer_out_of_bounds",
        FormatError::NonPositiveValue { .. } => "non_positive_value",
        FormatError::GenerationOverflow { .. } => "generation_overflow",
        FormatError::InvalidLibraryId { .. } => "invalid_library_id",
        FormatError::InvalidWriterId { .. } => "invalid_writer_id",
        FormatError::InvalidEntityId { .. } => "invalid_entity_id",
        FormatError::InvalidFieldName { .. } => "invalid_field_name",
        FormatError::InvalidDigest { .. } => "invalid_digest",
        FormatError::InvalidMediaType { .. } => "invalid_media_type",
        FormatError::InvalidObjectKey { .. } => "invalid_object_key",
        FormatError::ByteLengthMismatch { .. } => "byte_length_mismatch",
        FormatError::DigestMismatch { .. } => "digest_mismatch",
        FormatError::CrossLibraryObject { .. } => "cross_library_object",
        FormatError::CrossWriterObject { .. } => "cross_writer_object",
        FormatError::MisplacedObject { .. } => "misplaced_object",
        FormatError::ChunkKindMismatch { .. } => "chunk_kind_mismatch",
        FormatError::ChatBookIdMismatch { .. } => "chat_book_id_mismatch",
        FormatError::DuplicateCrossChunkRecord { .. } => "duplicate_cross_chunk_record",
        FormatError::MisplacedOrphanChatMessage { .. } => "misplaced_orphan_chat_message",
        FormatError::ChatMessageMissingParentInChunk { .. } => {
            "chat_message_missing_parent_in_chunk"
        }
        FormatError::DuplicateAuthoringPair { .. } => "duplicate_authoring_pair",
        FormatError::UnsortedCandidates { .. } => "unsorted_candidates",
        FormatError::SupersededWireCandidate { .. } => "superseded_wire_candidate",
        FormatError::EmptyChunkPayload { .. } => "empty_chunk_payload",
        FormatError::EmptyCoverageEntry { .. } => "empty_coverage_entry",
        FormatError::EmptyCollectionMembershipGroup { .. } => "empty_collection_membership_group",
        FormatError::ManifestBlobsUnsortedOrDuplicate { .. } => {
            "manifest_blobs_unsorted_or_duplicate"
        }
        FormatError::ConflictingBlobLength { .. } => "conflicting_blob_length",
        FormatError::ManifestBlobInventoryMismatch { .. } => "manifest_blob_inventory_mismatch",
        FormatError::ForbiddenDatabaseBlob { .. } => "forbidden_database_blob",
        FormatError::MissingChunk { .. } => "missing_chunk",
        FormatError::MergeValidation(_) => "merge_validation",
    }
}

fn collect_files_recursive(base: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(base, &path, out);
        } else {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_str()
                .unwrap()
                .replace('\\', "/");
            out.insert(rel);
        }
    }
}

#[test]
fn checked_in_positive_v2_format_byte_fixtures_verify_exact_bytes_and_states() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sync/format_fixtures/v2_draft/cases");
    let mut case_dirs: Vec<PathBuf> = fs::read_dir(&root)
        .expect("format_fixtures/v2_draft/cases directory must exist")
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    case_dirs.sort();
    assert_eq!(case_dirs.len(), 4, "expected 4 checked-in positive cases");

    for case_dir in case_dirs {
        let case_json = fs::read_to_string(case_dir.join("case.json")).unwrap();
        let case: PositiveFixtureCase = serde_json::from_str(&case_json).unwrap();
        let library = LibraryId::parse(&case.library_id).unwrap();

        let objects_dir = case_dir.join("objects");
        let mut actual_files = BTreeSet::new();
        collect_files_recursive(&objects_dir, &objects_dir, &mut actual_files);

        let expected_files: BTreeSet<String> =
            case.objects.iter().map(|o| o.file.clone()).collect();
        assert_eq!(
            expected_files.len(),
            case.objects.len(),
            "duplicate short local file in fixture {}",
            case.id
        );
        assert_eq!(
            actual_files, expected_files,
            "object file membership mismatch in fixture {}",
            case.id
        );

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let mut object_bytes: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
        for obj in &case.objects {
            let key = ObjectKey::parse(&obj.object_key).unwrap();
            let file_path = objects_dir.join(&obj.file);
            let rel_repo_path = file_path
                .strip_prefix(repo_root)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(
                rel_repo_path.len() < 180,
                "fixture path too long for Windows portability ({} chars): {rel_repo_path}",
                rel_repo_path.len()
            );
            let bytes = fs::read(&file_path).unwrap();
            assert_eq!(
                bytes.len() as u64,
                obj.byte_length,
                "byte length mismatch for {} ({}) in {}",
                obj.file,
                obj.object_key,
                case.id
            );
            let digest = Sha256Digest::from_bytes(&bytes);
            assert_eq!(
                digest.as_prefixed_str(),
                obj.digest,
                "SHA-256 digest mismatch for {} ({}) in {}",
                obj.file,
                obj.object_key,
                case.id
            );
            if !matches!(key, ObjectKey::Blob { .. }) {
                assert_canonical_sorted_keys(&bytes);
            }
            assert!(
                object_bytes.insert(key, bytes).is_none(),
                "duplicate object_key {} in {}",
                obj.object_key,
                case.id
            );
        }

        let mut latest_by_writer: BTreeMap<WriterId, ReplicaState> = BTreeMap::new();
        for gen_exp in &case.generations {
            let writer = validate_writer_id_canonical(&gen_exp.writer_id).unwrap();
            let manifest_key = ObjectKey::parse(&gen_exp.manifest_key).unwrap();
            let manifest_bytes = object_bytes
                .get(&manifest_key)
                .unwrap_or_else(|| panic!("missing manifest bytes for {}", gen_exp.manifest_key));
            assert_eq!(manifest_bytes.len() as u64, gen_exp.manifest_byte_length);
            assert_eq!(
                Sha256Digest::from_bytes(manifest_bytes).as_prefixed_str(),
                gen_exp.manifest_digest
            );

            let reconstructed = reconstruct_writer_generation(
                &library,
                Some(writer),
                &manifest_key,
                manifest_bytes,
                |k| object_bytes.get(k).cloned(),
            )
            .unwrap_or_else(|e| {
                panic!(
                    "reconstruction failed for {} gen {}: {e}",
                    case.id, gen_exp.generation
                )
            });

            assert_eq!(reconstructed.manifest.generation, gen_exp.generation);
            assert_eq!(reconstructed.state, gen_exp.expected_state);
            assert_eq!(reconstructed.state.project(), gen_exp.expected_projection);

            for blob_ref in &reconstructed.manifest.blobs {
                let raw = object_bytes.get(&blob_ref.object_key).unwrap_or_else(|| {
                    panic!("missing blob bytes {} for {}", blob_ref.object_key, case.id)
                });
                verify_blob_bytes(&library, blob_ref, &blob_ref.object_key, raw).unwrap();
            }

            let reencoded = encode_writer_generation(
                &library,
                writer,
                gen_exp.generation,
                &gen_exp.expected_state,
            )
            .unwrap();
            assert_eq!(reencoded.manifest_key, manifest_key);
            assert_eq!(reencoded.manifest_bytes, *manifest_bytes);
            for chunk in &reencoded.chunks {
                let on_disk = object_bytes.get(&chunk.chunk_ref.object_key).unwrap();
                assert_eq!(
                    chunk.bytes, *on_disk,
                    "re-encoded chunk byte drift for {} in {}",
                    chunk.chunk_ref.object_key, case.id
                );
            }

            latest_by_writer.insert(writer, reconstructed.state);
        }

        if let Some(expected_merged) = &case.expected_merged_state {
            let mut merged = ReplicaState::new();
            for state in latest_by_writer.values() {
                merged.merge_into(state).unwrap();
            }
            assert_eq!(merged, *expected_merged);
            if let Some(expected_proj) = &case.expected_merged_projection {
                assert_eq!(merged.project(), *expected_proj);
            }
        }
    }
}

#[test]
fn checked_in_negative_v2_format_byte_fixtures_fail_closed() {
    let neg_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sync/format_fixtures/v2_draft/negative");
    let manifest_raw = fs::read_to_string(neg_dir.join("cases.json"))
        .expect("format_fixtures/v2_draft/negative/cases.json must exist");
    let manifest: NegativeFixturesManifest = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest.cases.len(), 28, "expected 28 checked-in negative cases");

    let files_dir = neg_dir.join("files");
    let mut referenced_files: BTreeSet<String> = BTreeSet::new();

    for case in &manifest.cases {
        let library = LibraryId::parse(&case.library_id).unwrap();
        let writer = validate_writer_id_canonical(&case.writer_id).unwrap();

        if !case.manifest_file.is_empty() {
            referenced_files.insert(case.manifest_file.clone());
        }
        if let Some(ref bf) = case.blob_file {
            referenced_files.insert(bf.clone());
        }
        for rel in case.extra_objects.values() {
            referenced_files.insert(rel.clone());
        }

        let err = match case.kind.as_str() {
            "object_key" => ObjectKey::parse(&case.manifest_key).unwrap_err(),
            "blob_verify" => {
                let blob_key = ObjectKey::parse(case.blob_key.as_ref().unwrap()).unwrap();
                let expected_digest =
                    Sha256Digest::parse_canonical(case.blob_expected_digest.as_ref().unwrap())
                        .unwrap();
                let blob_ref = BlobRef {
                    object_key: ObjectKey::blob(library.clone(), expected_digest.clone()),
                    digest: expected_digest,
                    byte_length: case.blob_expected_length.unwrap(),
                };
                let raw = fs::read(files_dir.join(case.blob_file.as_ref().unwrap())).unwrap();
                verify_blob_bytes(&library, &blob_ref, &blob_key, &raw).unwrap_err()
            }
            "reconstruct" => {
                let manifest_key = ObjectKey::parse(&case.manifest_key).unwrap();
                let manifest_bytes = fs::read(files_dir.join(&case.manifest_file)).unwrap();
                let mut chunks = BTreeMap::new();
                for (key_str, rel_file) in &case.extra_objects {
                    let key = ObjectKey::parse(key_str).unwrap();
                    let bytes = fs::read(files_dir.join(rel_file)).unwrap();
                    chunks.insert(key, bytes);
                }
                reconstruct_writer_generation(
                    &library,
                    Some(writer),
                    &manifest_key,
                    &manifest_bytes,
                    |k| chunks.get(k).cloned(),
                )
                .unwrap_err()
            }
            other => panic!("unknown negative fixture kind {other} in {}", case.id),
        };

        assert_eq!(
            format_error_tag(&err),
            case.expected_error_tag,
            "negative case {} returned unexpected error: {err:?}",
            case.id
        );
    }

    let mut actual_files = BTreeSet::new();
    collect_files_recursive(&files_dir, &files_dir, &mut actual_files);
    assert_eq!(
        actual_files, referenced_files,
        "negative fixture files directory must have no unreferenced files"
    );
}

#[test]
fn strict_struct_shapes_required_nullables_escapes_and_future_version_probe() {
    let library = lib_id("lib-strict-shape");
    let wa = writer_a();
    let m1 = ObjectKey::manifest(library.clone(), wa, 1).unwrap();

    // 1. Positional array replacing chunks struct fails closed.
    let arr_chunks = format!(
        r#"{{"blobs":[],"chunks":[null,null,{{}},null,null],"format_version":2,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{wa}"}}"#,
        library.as_str()
    );
    assert!(matches!(
        decode_manifest(&library, Some(wa), &m1, arr_chunks.as_bytes()),
        Err(FormatError::MalformedJson { .. })
    ));

    // 2. Omitting declared nullable fields from chunks fails closed.
    let missing_chunks = format!(
        r#"{{"blobs":[],"chunks":{{"chat_histories":{{}}}},"format_version":2,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{wa}"}}"#,
        library.as_str()
    );
    assert!(matches!(
        decode_manifest(&library, Some(wa), &m1, missing_chunks.as_bytes()),
        Err(FormatError::MalformedJson { .. })
    ));

    // 3. Explicit nulls + valid JSON escapes (\u00e9, \/, surrogate pairs) still decode cleanly!
    let valid_empty = format!(
        r#"{{"blobs":[],"chunks":{{"annotations":null,"catalog":null,"chat_histories":{{}},"orphan_chat_messages":null,"reading_state":null}},"format_version":2,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{wa}"}}"#,
        library.as_str()
    );
    assert!(decode_manifest(&library, Some(wa), &m1, valid_empty.as_bytes()).is_ok());

    let escaped_rs = format!(
        r#"{{"chunk_kind":"reading_state","format_version":2,"library_id":"{}","protection_mode":"unencrypted_test_draft","reading_states":{{"book-1":{{"book_id":"book-1","position":{{"candidates":[{{"author":{{"counter":1,"writer":"{wa}"}},"supersedes":{{}},"value":{{"locator":"epubcfi(\/6\/4[caf\u00e9-\uD83D\uDCDA])","progress":50,"status":"reading"}}}}]}}}}}},"writer_id":"{wa}"}}"#,
        library.as_str()
    );
    let rs_digest = Sha256Digest::from_bytes(escaped_rs.as_bytes());
    let rs_ref = ChunkRef {
        object_key: ObjectKey::chunk(library.clone(), wa, ChunkKind::ReadingState, rs_digest.clone()),
        digest: rs_digest,
        byte_length: escaped_rs.len() as u64,
    };
    let decoded_rs =
        decode_reading_state_chunk(&library, wa, &rs_ref, escaped_rs.as_bytes()).unwrap();
    assert_eq!(
        decoded_rs.reading_states["book-1"].position.candidates()[0]
            .value
            .locator
            .as_deref(),
        Some("epubcfi(/6/4[caf\u{00e9}-📚])")
    );

    // 4. Nested record omitting nullable field (`note` candidate `value` / `text_content` / `cover_ref`) fails closed.
    let missing_note_val = format!(
        r#"{{"bookmarks":{{}},"chunk_kind":"annotations","format_version":2,"highlights":{{"hl-1":{{"book_id":"book-1","cfi_range":"epubcfi(/6/2)","color":{{"candidates":[]}},"created_at":null,"id":"hl-1","lifecycle":{{"candidates":[]}},"note":{{"candidates":[{{"author":{{"counter":1,"writer":"{wa}"}},"supersedes":{{}}}}]}},"text_content":null}}}},"library_id":"{}","protection_mode":"unencrypted_test_draft","vocab_words":{{}},"writer_id":"{wa}"}}"#,
        library.as_str()
    );
    let ann_digest = Sha256Digest::from_bytes(missing_note_val.as_bytes());
    let ann_ref = ChunkRef {
        object_key: ObjectKey::chunk(library.clone(), wa, ChunkKind::Annotations, ann_digest.clone()),
        digest: ann_digest,
        byte_length: missing_note_val.len() as u64,
    };
    assert!(matches!(
        decode_annotations_chunk(&library, wa, &ann_ref, missing_note_val.as_bytes()),
        Err(FormatError::MalformedJson { .. })
    ));

    // 5. Unknown format_version 3 with array-shaped chunks STILL reports UnsupportedFormatVersion!
    let future_v3 = format!(
        r#"{{"blobs":[],"chunks":[null],"format_version":3,"generation":1,"library_id":"{}","protection_mode":"unencrypted_test_draft","writer_id":"{wa}"}}"#,
        library.as_str()
    );
    assert!(matches!(
        decode_manifest(&library, Some(wa), &m1, future_v3.as_bytes()),
        Err(FormatError::UnsupportedFormatVersion { version: 3 })
    ));
}

#[test]
fn public_chunk_decoders_validate_chunk_ref_key_and_library_id_deserialize_validates() {
    let library = lib_id("lib-key-check");
    let other_library = lib_id("lib-other-check");
    let wa = writer_a();
    let wb = writer_b();

    // LibraryId Deserialize must route through LibraryId::parse!
    assert!(serde_json::from_str::<LibraryId>(r#""lib-valid-01""#).is_ok());
    assert!(serde_json::from_str::<LibraryId>(r#""Lib-Upper""#).is_err());
    assert!(serde_json::from_str::<LibraryId>(r#""../escape""#).is_err());
    assert!(serde_json::from_str::<LibraryId>(r#""""#).is_err());

    // Build a valid catalog chunk, then pass a ChunkRef with a Blob key / wrong kind / wrong writer / wrong library.
    let (epub_ref, _, _) = make_blob(b"PK\x03\x04key-check-epub", "application/epub+zip");
    let mut rep = Replica::new(wa, 0, ReplicaState::new()).unwrap();
    rep.create_book(
        "book-1".to_string(),
        BookFormat::Epub,
        epub_ref,
        None,
        1000,
        "Key Check".to_string(),
        "Author".to_string(),
        None,
        None,
        None,
    )
    .unwrap();
    let enc = encode_writer_generation(&library, wa, 1, rep.state()).unwrap();
    let cat = enc.chunks.iter().find(|c| c.kind == ChunkKind::Catalog).unwrap();

    // Blob key in ChunkRef -> MisplacedObject
    let blob_key_ref = ChunkRef {
        object_key: ObjectKey::blob(library.clone(), cat.chunk_ref.digest.clone()),
        digest: cat.chunk_ref.digest.clone(),
        byte_length: cat.chunk_ref.byte_length,
    };
    assert!(matches!(
        decode_catalog_chunk(&library, wa, &blob_key_ref, &cat.bytes),
        Err(FormatError::MisplacedObject { .. })
    ));

    // Wrong chunk kind key -> MisplacedObject
    let wrong_kind_ref = ChunkRef {
        object_key: ObjectKey::chunk(
            library.clone(),
            wa,
            ChunkKind::ReadingState,
            cat.chunk_ref.digest.clone(),
        ),
        digest: cat.chunk_ref.digest.clone(),
        byte_length: cat.chunk_ref.byte_length,
    };
    assert!(matches!(
        decode_catalog_chunk(&library, wa, &wrong_kind_ref, &cat.bytes),
        Err(FormatError::MisplacedObject { .. })
    ));

    // Cross-writer key -> CrossWriterObject
    let cross_writer_ref = ChunkRef {
        object_key: ObjectKey::chunk(
            library.clone(),
            wb,
            ChunkKind::Catalog,
            cat.chunk_ref.digest.clone(),
        ),
        digest: cat.chunk_ref.digest.clone(),
        byte_length: cat.chunk_ref.byte_length,
    };
    assert!(matches!(
        decode_catalog_chunk(&library, wa, &cross_writer_ref, &cat.bytes),
        Err(FormatError::CrossWriterObject { .. })
    ));

    // Cross-library key -> CrossLibraryObject
    let cross_lib_ref = ChunkRef {
        object_key: ObjectKey::chunk(
            other_library,
            wa,
            ChunkKind::Catalog,
            cat.chunk_ref.digest.clone(),
        ),
        digest: cat.chunk_ref.digest.clone(),
        byte_length: cat.chunk_ref.byte_length,
    };
    assert!(matches!(
        decode_catalog_chunk(&library, wa, &cross_lib_ref, &cat.bytes),
        Err(FormatError::CrossLibraryObject { .. })
    ));
}

#[test]
fn verify_blob_bytes_rejects_sqlite_db_wal_and_journal_headers_even_when_digest_matches() {
    let library = lib_id("lib-blob-privacy");
    let payloads: &[(&str, Vec<u8>)] = &[
        ("SQLite database", b"SQLite format 3\0synthetic".to_vec()),
        (
            "SQLite WAL LE",
            [0x37, 0x7f, 0x06, 0x82, 0x00, 0x2d, 0xe2, 0x18, 0, 0, 0, 0].to_vec(),
        ),
        (
            "SQLite WAL BE",
            [0x37, 0x7f, 0x06, 0x83, 0x00, 0x2d, 0xe2, 0x18, 0, 0, 0, 0].to_vec(),
        ),
        (
            "SQLite rollback journal",
            [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7, 0, 0, 0, 0].to_vec(),
        ),
    ];
    for (label, bytes) in payloads {
        let digest = Sha256Digest::from_bytes(bytes);
        let key = ObjectKey::blob(library.clone(), digest.clone());
        let blob_ref = BlobRef {
            object_key: key.clone(),
            digest,
            byte_length: bytes.len() as u64,
        };
        let err = verify_blob_bytes(&library, &blob_ref, &key, bytes).unwrap_err();
        assert!(
            matches!(err, FormatError::ForbiddenDatabaseBlob { .. }),
            "expected ForbiddenDatabaseBlob for {label}, got {err:?}"
        );
    }
}

#[test]
fn provider_managed_runtime_mode_separation_and_disclosure_constants() {
    use crate::sync::publish::{validate_protection_mode_for_runtime, PublishError, PublicationRuntimeMode};

    assert_eq!(ProtectionMode::ProviderManaged.as_str(), "provider_managed");
    assert_eq!(
        ProtectionMode::UnencryptedTestDraft.as_str(),
        "unencrypted_test_draft"
    );
    assert!(PROVIDER_MANAGED_DISCLOSURE_ID.contains("provider_managed"));
    assert!(
        PROVIDER_MANAGED_DISCLOSURE_TEXT.contains("does not encrypt")
            && PROVIDER_MANAGED_DISCLOSURE_TEXT.contains("books")
            && PROVIDER_MANAGED_DISCLOSURE_TEXT.contains("covers")
            && PROVIDER_MANAGED_DISCLOSURE_TEXT.contains("notes")
            && PROVIDER_MANAGED_DISCLOSURE_TEXT.contains("chats")
    );

    // OfflineSimulator accepts ONLY UnencryptedTestDraft (rejects ProviderManaged).
    assert!(validate_protection_mode_for_runtime(
        ProtectionMode::UnencryptedTestDraft,
        PublicationRuntimeMode::OfflineSimulator,
    )
    .is_ok());
    assert!(matches!(
        validate_protection_mode_for_runtime(
            ProtectionMode::ProviderManaged,
            PublicationRuntimeMode::OfflineSimulator,
        ),
        Err(PublishError::ProductionProtectionModeRejectedInSimulator)
    ));

    // Production accepts ONLY ProviderManaged (rejects UnencryptedTestDraft).
    assert!(validate_protection_mode_for_runtime(
        ProtectionMode::ProviderManaged,
        PublicationRuntimeMode::Production,
    )
    .is_ok());
    assert!(matches!(
        validate_protection_mode_for_runtime(
            ProtectionMode::UnencryptedTestDraft,
            PublicationRuntimeMode::Production,
        ),
        Err(PublishError::DraftProtectionModeRejectedOutsideSimulator)
    ));
}

#[test]
fn checked_in_positive_v2_provider_managed_fixtures_verify_exact_bytes_and_states() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/sync/format_fixtures/v2_provider_managed/cases");
    let mut case_dirs: Vec<PathBuf> = fs::read_dir(&root)
        .expect("format_fixtures/v2_provider_managed/cases directory must exist")
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    case_dirs.sort();
    assert_eq!(
        case_dirs.len(),
        2,
        "expected 2 checked-in positive provider_managed cases"
    );

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    for case_dir in case_dirs {
        let case_json = fs::read_to_string(case_dir.join("case.json")).unwrap();
        let case: PositiveFixtureCase = serde_json::from_str(&case_json).unwrap();
        let library = LibraryId::parse(&case.library_id).unwrap();

        let objects_dir = case_dir.join("objects");
        let mut actual_files = BTreeSet::new();
        collect_files_recursive(&objects_dir, &objects_dir, &mut actual_files);
        let expected_files: BTreeSet<String> =
            case.objects.iter().map(|o| o.file.clone()).collect();
        assert_eq!(actual_files, expected_files, "membership mismatch in {}", case.id);

        let mut object_bytes: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
        for obj in &case.objects {
            let key = ObjectKey::parse(&obj.object_key).unwrap();
            let file_path = objects_dir.join(&obj.file);
            let rel_repo_path = file_path.strip_prefix(repo_root).unwrap().to_str().unwrap();
            assert!(
                rel_repo_path.len() < 180,
                "fixture path too long for Windows portability ({} chars): {rel_repo_path}",
                rel_repo_path.len()
            );
            let bytes = fs::read(&file_path).unwrap();
            assert_eq!(bytes.len() as u64, obj.byte_length);
            assert_eq!(Sha256Digest::from_bytes(&bytes).as_prefixed_str(), obj.digest);
            if !matches!(key, ObjectKey::Blob { .. }) {
                assert_canonical_sorted_keys(&bytes);
            }
            assert!(object_bytes.insert(key, bytes).is_none());
        }

        let mut latest_by_writer: BTreeMap<WriterId, ReplicaState> = BTreeMap::new();
        for gen_exp in &case.generations {
            let writer = validate_writer_id_canonical(&gen_exp.writer_id).unwrap();
            let manifest_key = ObjectKey::parse(&gen_exp.manifest_key).unwrap();
            let manifest_bytes = object_bytes.get(&manifest_key).unwrap();
            let reconstructed = reconstruct_writer_generation(
                &library,
                Some(writer),
                &manifest_key,
                manifest_bytes,
                |k| object_bytes.get(k).cloned(),
            )
            .unwrap();
            assert_eq!(
                reconstructed.manifest.protection_mode,
                ProtectionMode::ProviderManaged
            );
            assert_eq!(reconstructed.manifest.generation, gen_exp.generation);
            assert_eq!(reconstructed.state, gen_exp.expected_state);
            assert_eq!(reconstructed.state.project(), gen_exp.expected_projection);

            for blob_ref in &reconstructed.manifest.blobs {
                let raw = object_bytes.get(&blob_ref.object_key).unwrap();
                verify_blob_bytes(&library, blob_ref, &blob_ref.object_key, raw).unwrap();
            }

            let reencoded = encode_writer_generation_with_mode(
                &library,
                writer,
                gen_exp.generation,
                &gen_exp.expected_state,
                ProtectionMode::ProviderManaged,
            )
            .unwrap();
            assert_eq!(reencoded.manifest_key, manifest_key);
            assert_eq!(reencoded.manifest_bytes, *manifest_bytes);
            for chunk in &reencoded.chunks {
                let on_disk = object_bytes.get(&chunk.chunk_ref.object_key).unwrap();
                assert_eq!(chunk.bytes, *on_disk);
            }

            latest_by_writer.insert(writer, reconstructed.state);
        }

        if let Some(expected_merged) = &case.expected_merged_state {
            let mut merged = ReplicaState::new();
            for state in latest_by_writer.values() {
                merged.merge_into(state).unwrap();
            }
            assert_eq!(merged, *expected_merged);
            if let Some(expected_proj) = &case.expected_merged_projection {
                assert_eq!(merged.project(), *expected_proj);
            }
        }
    }
}

#[test]
fn checked_in_negative_v2_provider_managed_fixtures_fail_closed() {
    let neg_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/sync/format_fixtures/v2_provider_managed/negative");
    let manifest_raw = fs::read_to_string(neg_dir.join("cases.json")).unwrap();
    let manifest: NegativeFixturesManifest = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest.cases.len(), 4);

    let files_dir = neg_dir.join("files");
    let mut referenced_files: BTreeSet<String> = BTreeSet::new();
    for case in &manifest.cases {
        let library = LibraryId::parse(&case.library_id).unwrap();
        let writer = validate_writer_id_canonical(&case.writer_id).unwrap();
        referenced_files.insert(case.manifest_file.clone());
        for rel in case.extra_objects.values() {
            referenced_files.insert(rel.clone());
        }
        let manifest_key = ObjectKey::parse(&case.manifest_key).unwrap();
        let manifest_bytes = fs::read(files_dir.join(&case.manifest_file)).unwrap();
        let mut chunks = BTreeMap::new();
        for (key_str, rel_file) in &case.extra_objects {
            let key = ObjectKey::parse(key_str).unwrap();
            let bytes = fs::read(files_dir.join(rel_file)).unwrap();
            chunks.insert(key, bytes);
        }
        let err = reconstruct_writer_generation(
            &library,
            Some(writer),
            &manifest_key,
            &manifest_bytes,
            |k| chunks.get(k).cloned(),
        )
        .unwrap_err();
        assert_eq!(
            format_error_tag(&err),
            case.expected_error_tag,
            "negative case {} returned unexpected error: {err:?}",
            case.id
        );
    }

    let mut actual_files = BTreeSet::new();
    collect_files_recursive(&files_dir, &files_dir, &mut actual_files);
    assert_eq!(actual_files, referenced_files);
}

#[test]
fn swift_generated_v2_provider_managed_fixture_verifies_in_rust_reader() {
    // Pinned read-only from yicheng47/quill-ios commit
    // `84bdf1fd9dd4809b51d13854e3226673c4d9b346`, path
    // `QuillTests/Fixtures/sync/v2_provider_managed` (tree
    // `67544d1c882d1adbec7198d199437ebf8115384f`). Do NOT edit expected bytes.
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/sync/format_fixtures/v2_provider_managed_ios");
    let case_json = fs::read_to_string(fixture_dir.join("case.json"))
        .expect("v2_provider_managed_ios/case.json must exist");
    let raw_case: serde_json::Value = serde_json::from_str(&case_json).unwrap();
    assert_eq!(raw_case["format_version"], serde_json::json!(2));
    assert_eq!(
        raw_case["protection_mode"],
        serde_json::json!("provider_managed")
    );

    let case: PositiveFixtureCase = serde_json::from_str(&case_json).unwrap();
    let library = LibraryId::parse(&case.library_id).unwrap();

    let objects_dir = fixture_dir.join("objects");
    let mut actual_files = BTreeSet::new();
    collect_files_recursive(&objects_dir, &objects_dir, &mut actual_files);
    let expected_files: BTreeSet<String> = case.objects.iter().map(|o| o.file.clone()).collect();
    assert_eq!(
        actual_files, expected_files,
        "object inventory mismatch in Swift fixture {}",
        case.id
    );

    let mut object_bytes: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
    let mut blob_count = 0usize;
    for obj in &case.objects {
        let key = ObjectKey::parse(&obj.object_key).unwrap();
        let bytes = fs::read(objects_dir.join(&obj.file)).unwrap();
        assert_eq!(
            bytes.len() as u64,
            obj.byte_length,
            "byte_length mismatch for Swift object {}",
            obj.file
        );
        assert_eq!(
            Sha256Digest::from_bytes(&bytes).as_prefixed_str(),
            obj.digest,
            "sha256 digest mismatch for Swift object {}",
            obj.file
        );
        if matches!(key, ObjectKey::Blob { .. }) {
            blob_count += 1;
        } else {
            // Verify strict valid UTF-8 and canonical sorted keys on every
            // Swift-emitted JSON manifest and chunk.
            assert!(
                std::str::from_utf8(&bytes).is_ok(),
                "Swift JSON object {} is not valid UTF-8",
                obj.file
            );
            assert_canonical_sorted_keys(&bytes);
        }
        assert!(object_bytes.insert(key, bytes).is_none());
    }
    assert_eq!(blob_count, 3, "expected EPUB, PDF, and cover blobs");

    // Reconstruct every Swift writer generation and verify exact state,
    // projection, protection_mode, and actual blobs.
    assert_eq!(case.generations.len(), 2, "expected 2 Swift writers");
    let mut latest_by_writer: BTreeMap<WriterId, ReplicaState> = BTreeMap::new();
    let mut verified_blob_keys = BTreeSet::new();
    for gen_exp in &case.generations {
        let writer = validate_writer_id_canonical(&gen_exp.writer_id).unwrap();
        let manifest_key = ObjectKey::parse(&gen_exp.manifest_key).unwrap();
        let manifest_bytes = object_bytes.get(&manifest_key).unwrap();
        assert_eq!(manifest_bytes.len() as u64, gen_exp.manifest_byte_length);
        assert_eq!(
            Sha256Digest::from_bytes(manifest_bytes).as_prefixed_str(),
            gen_exp.manifest_digest
        );

        let reconstructed = reconstruct_writer_generation(
            &library,
            Some(writer),
            &manifest_key,
            manifest_bytes,
            |k| object_bytes.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(reconstructed.manifest.format_version, FORMAT_VERSION);
        assert_eq!(
            reconstructed.manifest.protection_mode,
            ProtectionMode::ProviderManaged
        );
        assert_eq!(reconstructed.manifest.generation, gen_exp.generation);
        assert_eq!(
            reconstructed.state, gen_exp.expected_state,
            "per-writer ReplicaState mismatch for Swift writer {}",
            gen_exp.writer_id
        );
        assert_eq!(
            reconstructed.state.project(),
            gen_exp.expected_projection,
            "per-writer ReplicaProjection mismatch for Swift writer {}",
            gen_exp.writer_id
        );

        for blob_ref in &reconstructed.manifest.blobs {
            let raw = object_bytes.get(&blob_ref.object_key).unwrap();
            verify_blob_bytes(&library, blob_ref, &blob_ref.object_key, raw).unwrap();
            verified_blob_keys.insert(blob_ref.object_key.clone());
        }

        // Confirm Rust re-encoding of the Swift writer state decodes back to
        // identical normalized state and projection in `provider_managed` mode.
        let reencoded = encode_writer_generation_with_mode(
            &library,
            writer,
            gen_exp.generation,
            &reconstructed.state,
            ProtectionMode::ProviderManaged,
        )
        .unwrap();
        assert_eq!(reencoded.manifest_key, manifest_key);
        let mut rust_objects: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
        for chunk in &reencoded.chunks {
            rust_objects.insert(chunk.chunk_ref.object_key.clone(), chunk.bytes.clone());
        }
        let round_trip = reconstruct_writer_generation(
            &library,
            Some(writer),
            &reencoded.manifest_key,
            &reencoded.manifest_bytes,
            |k| rust_objects.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(round_trip.state, gen_exp.expected_state);
        assert_eq!(round_trip.state.project(), gen_exp.expected_projection);

        latest_by_writer.insert(writer, reconstructed.state);
    }
    assert_eq!(
        verified_blob_keys.len(),
        3,
        "all 3 blobs (EPUB, PDF, PNG cover) must be referenced and verified"
    );

    // Two-writer merged state and projection verification in BOTH merge orders
    // plus idempotent replay.
    let expected_merged = case
        .expected_merged_state
        .as_ref()
        .expect("Swift fixture must specify expected_merged_state");
    let expected_merged_proj = case
        .expected_merged_projection
        .as_ref()
        .expect("Swift fixture must specify expected_merged_projection");

    let writer_states: Vec<&ReplicaState> = latest_by_writer.values().collect();
    let mut merged = ReplicaState::new();
    for state in &writer_states {
        merged.merge_into(state).unwrap();
    }
    assert_eq!(
        merged, *expected_merged,
        "two-writer merged ReplicaState mismatch on Swift fixture (forward order)"
    );
    let mut merged_rev = ReplicaState::new();
    for state in writer_states.iter().rev() {
        merged_rev.merge_into(state).unwrap();
    }
    assert_eq!(
        merged_rev, *expected_merged,
        "two-writer merged ReplicaState mismatch on Swift fixture (reverse order)"
    );
    // Idempotent replay of both writers produces zero drift.
    for state in &writer_states {
        merged_rev.merge_into(state).unwrap();
    }
    assert_eq!(
        merged_rev, *expected_merged,
        "two-writer merged ReplicaState mismatch on Swift fixture (after replay)"
    );
    let merged_proj = merged.project();
    assert_eq!(
        merged_proj, *expected_merged_proj,
        "two-writer merged ReplicaProjection mismatch on Swift fixture"
    );

    // Explicit raw UTF-8 byte assertions: mixed-case iOS UUID preserved
    // verbatim, CJK + emoji + NFC/NFD preserved at exact byte granularity,
    // and PDF locator `pdf:v1:p12` preserved intact.
    let epub_book = merged_proj
        .books
        .get("E621E1F8-C36C-495A-93FC-0C247A3E6E5F")
        .expect("mixed-case iOS UUID book must be preserved verbatim");
    assert_eq!(
        epub_book.title.as_deref().map(str::as_bytes),
        Some("Café — 日本語読書 📖".as_bytes())
    );
    let desc = epub_book
        .description
        .as_deref()
        .expect("description present");
    assert!(
        desc.as_bytes()
            .windows("caf\u{00E9}".len())
            .any(|w| w == "caf\u{00E9}".as_bytes()),
        "NFC bytes must be preserved verbatim"
    );
    assert!(
        desc.as_bytes()
            .windows("cafe\u{0301}".len())
            .any(|w| w == "cafe\u{0301}".as_bytes()),
        "NFD bytes must be preserved verbatim"
    );

    let pdf_rs = merged_proj
        .reading_states
        .get("book-pdf-managed-02")
        .expect("PDF reading state present");
    let pdf_pos = pdf_rs
        .projected
        .as_ref()
        .expect("PDF projected reading position present");
    assert_eq!(pdf_pos.progress, 100);
    assert_eq!(pdf_pos.locator.as_deref(), Some("pdf:v1:p12"));

    // Verify competing highlight notes preserve distinct raw NFC vs NFD UTF-8
    // bytes across both Swift writers!
    let hl_record = merged
        .highlights
        .values()
        .find(|h| h.note.candidates.len() == 2)
        .expect("expected competing NFC/NFD highlight notes from both Swift writers");
    let raw_note_bytes: BTreeSet<&[u8]> = hl_record
        .note
        .candidates
        .iter()
        .filter_map(|c| c.value.as_deref().map(str::as_bytes))
        .collect();
    assert_eq!(
        raw_note_bytes.len(),
        2,
        "NFC and NFD highlight note candidates must remain distinct raw UTF-8 byte sequences"
    );
    assert!(raw_note_bytes
        .iter()
        .any(|b| b.windows("caf\u{00E9}".len()).any(|w| w == "caf\u{00E9}".as_bytes())));
    assert!(raw_note_bytes
        .iter()
        .any(|b| b.windows("cafe\u{0301}".len()).any(|w| w == "cafe\u{0301}".as_bytes())));
}
