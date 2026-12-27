//! Reproducible shared migration baseline wire object, fail-closed
//! verification, authority checks against remote v2 state, subsequent legacy
//! write detection, and SQLite persistence (#370 M5a).
//!
//! Wire location: `v2/libraries/<library-id>/migrations/sha256-<64-hex>.json`
//!
//! Privacy invariants:
//! - Zero raw device UUIDs (only domain-separated `sha256:<64-hex>` hashes).
//! - Zero local file/cover paths, `.icloud_setting` paths, credentials,
//!   secrets, app settings, install tokens, raw logs, or raw SQLite bytes.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::Db;
use crate::sync::format::{
    deserialize_strict, parse_strict_json_object, probe_strict_header, validate_entity_id,
    validate_media_type, validate_merged_state_wire_invariants, validate_writer_id_canonical,
    FormatError, LibraryId, ObjectKey, ProtectionMode, Sha256Digest, FORMAT_VERSION, MAX_WIRE_INT,
};
use crate::sync::merge::{
    AuthoringPair, BookFormat, BookRecord, BookmarkRecord, ChatMessageRecord, ChatRecord,
    CollectionMembershipRecord, CollectionRecord, ContentRef, FieldCandidate, FieldRegister,
    HighlightRecord, LifecycleState, MembershipState, ReadingPosition, ReadingStateRecord,
    ReadingStatus, ReplicaState, ReviewCounter, VersionVector, VocabMastery, VocabSchedule,
    VocabWordRecord, WriterId,
};
use crate::sync::publish::{
    compute_state_fingerprint, validate_protection_mode_for_runtime, ObjectMeta,
    PublicationRuntimeMode, SyncObjectProvider,
};

use super::inventory::{
    LegacySourceInventory, LegacyWriterCoverage, MaterializedLibrary, VerifiedAssetState,
    PRE_SYNC_DEVICE_SENTINEL,
};
use super::legacy_source::hash_legacy_device_id;
use super::{ensure_recovery_schema_ready_on, RecoveryError, RecoveryResult};

pub const MIGRATION_BASELINE_VERSION: u32 = 1;

// -----------------------------------------------------------------------------
// Canonical wire DTOs (strict ascending ASCII field order at every depth)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineContentRef {
    pub byte_length: i64,
    pub digest: String,
    pub media_type: String,
}

impl BaselineContentRef {
    pub fn from_content_ref(cr: &ContentRef) -> RecoveryResult<Self> {
        let byte_length = i64::try_from(cr.byte_length).map_err(|_| {
            RecoveryError::Format(FormatError::IntegerOutOfBounds {
                field: "byte_length",
                detail: format!("{} exceeds i64::MAX", cr.byte_length),
            })
        })?;
        if byte_length <= 0 {
            return Err(RecoveryError::Format(FormatError::NonPositiveValue {
                field: "byte_length",
            }));
        }
        let digest = Sha256Digest::parse_canonical(&cr.digest)?;
        validate_media_type(&cr.media_type)?;
        Ok(Self {
            byte_length,
            digest: digest.as_prefixed_str(),
            media_type: cr.media_type.clone(),
        })
    }

    pub fn to_content_ref(&self) -> RecoveryResult<ContentRef> {
        if self.byte_length <= 0 {
            return Err(RecoveryError::Format(FormatError::NonPositiveValue {
                field: "byte_length",
            }));
        }
        let digest = Sha256Digest::parse_canonical(&self.digest)?;
        validate_media_type(&self.media_type)?;
        ContentRef::new(
            digest.as_prefixed_str(),
            self.byte_length as u64,
            self.media_type.clone(),
        )
        .map_err(RecoveryError::Merge)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineReadingPosition {
    pub locator: Option<String>,
    pub progress: i64,
    pub status: String,
}

impl BaselineReadingPosition {
    pub fn from_position(pos: &ReadingPosition) -> Self {
        Self {
            locator: pos.locator.clone(),
            progress: i64::from(pos.progress),
            status: pos.status.as_str().to_string(),
        }
    }

    pub fn to_position(&self) -> RecoveryResult<ReadingPosition> {
        let status = match self.status.as_str() {
            "unread" => ReadingStatus::Unread,
            "reading" => ReadingStatus::Reading,
            "finished" => ReadingStatus::Finished,
            other => {
                return Err(RecoveryError::CorruptState(format!(
                    "invalid baseline reading status {other:?}"
                )))
            }
        };
        if !(0..=100).contains(&self.progress) {
            return Err(RecoveryError::Format(FormatError::IntegerOutOfBounds {
                field: "progress",
                detail: format!("{} outside 0..=100", self.progress),
            }));
        }
        ReadingPosition::new(status, self.progress as u8, self.locator.clone())
            .map_err(RecoveryError::Merge)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineWriterCoverageWire {
    pub device_id_hash: String,
    pub event_count: i64,
    pub log_digest: Option<String>,
    pub max_event_id: Option<String>,
    pub max_event_ts: Option<i64>,
    pub min_event_id: Option<String>,
    pub snapshot_digest: Option<String>,
    pub snapshot_generated_at: Option<i64>,
    pub snapshot_id: Option<String>,
}

impl BaselineWriterCoverageWire {
    fn from_coverage(cov: &LegacyWriterCoverage) -> RecoveryResult<Self> {
        let _ = Sha256Digest::parse_canonical(&cov.device_id_hash)?;
        let event_count = i64::try_from(cov.event_count).map_err(|_| {
            RecoveryError::Format(FormatError::IntegerOutOfBounds {
                field: "event_count",
                detail: format!("{} exceeds i64::MAX", cov.event_count),
            })
        })?;
        Ok(Self {
            device_id_hash: cov.device_id_hash.clone(),
            event_count,
            log_digest: cov.log_digest.clone(),
            max_event_id: cov.max_event_id.clone(),
            max_event_ts: cov.max_event_ts,
            min_event_id: cov.min_event_id.clone(),
            snapshot_digest: cov.snapshot_digest.clone(),
            snapshot_generated_at: cov.snapshot_generated_at,
            snapshot_id: cov.snapshot_id.clone(),
        })
    }

    pub fn to_coverage(&self) -> RecoveryResult<LegacyWriterCoverage> {
        let _ = Sha256Digest::parse_canonical(&self.device_id_hash)?;
        if self.event_count < 0 {
            return Err(RecoveryError::Format(FormatError::IntegerOutOfBounds {
                field: "event_count",
                detail: "negative event_count".to_string(),
            }));
        }
        if let Some(ref d) = self.log_digest {
            let _ = Sha256Digest::parse_canonical(d)?;
        }
        if let Some(ref d) = self.snapshot_digest {
            let _ = Sha256Digest::parse_canonical(d)?;
        }
        Ok(LegacyWriterCoverage {
            device_id_hash: self.device_id_hash.clone(),
            snapshot_id: self.snapshot_id.clone(),
            snapshot_generated_at: self.snapshot_generated_at,
            snapshot_digest: self.snapshot_digest.clone(),
            min_event_id: self.min_event_id.clone(),
            max_event_id: self.max_event_id.clone(),
            max_event_ts: self.max_event_ts,
            event_count: self.event_count as u64,
            log_digest: self.log_digest.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineBookProvenance {
    pub author: String,
    pub author_counter: i64,
    pub cover_ref: Option<BaselineContentRef>,
    pub created_at: i64,
    pub description: Option<String>,
    pub description_counter: i64,
    pub file_ref: BaselineContentRef,
    pub format: String,
    pub genre: Option<String>,
    pub genre_counter: i64,
    pub legacy_updated_at: i64,
    pub legacy_updated_by_device_hash: Option<String>,
    pub lifecycle_counter: i64,
    pub reading_position: BaselineReadingPosition,
    pub reading_state_counter: i64,
    pub title: String,
    pub title_counter: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineHighlightProvenance {
    pub book_id: String,
    pub cfi_range: String,
    pub color: String,
    pub color_counter: i64,
    pub created_at: i64,
    pub legacy_updated_at: i64,
    pub legacy_updated_by_device_hash: Option<String>,
    pub lifecycle_counter: i64,
    pub note: Option<String>,
    pub note_counter: i64,
    pub text_content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineBookmarkProvenance {
    pub book_id: String,
    pub cfi: String,
    pub created_at: i64,
    pub label: Option<String>,
    pub label_counter: i64,
    pub legacy_updated_at: i64,
    pub lifecycle_counter: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineVocabProvenance {
    pub book_id: String,
    pub cfi: Option<String>,
    pub context_explanation: Option<String>,
    pub context_sentence: Option<String>,
    pub created_at: i64,
    pub definition: String,
    pub legacy_updated_at: i64,
    pub legacy_updated_by_device_hash: Option<String>,
    pub lifecycle_counter: i64,
    pub mastery: String,
    pub next_review_at: Option<i64>,
    pub review_count: i64,
    pub schedule_counter: i64,
    pub word: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineCollectionProvenance {
    pub created_at: i64,
    pub legacy_updated_at: i64,
    pub legacy_updated_by_device_hash: Option<String>,
    pub lifecycle_counter: i64,
    pub name: String,
    pub name_counter: i64,
    pub sort_order: i64,
    pub sort_order_counter: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineMembershipProvenance {
    pub created_at: i64,
    pub legacy_updated_at: i64,
    pub legacy_updated_by_device_hash: Option<String>,
    pub state_counter: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineChatProvenance {
    pub book_id: String,
    pub created_at: i64,
    pub legacy_updated_at: i64,
    pub legacy_updated_by_device_hash: Option<String>,
    pub lifecycle_counter: i64,
    pub metadata: Option<String>,
    pub model: Option<String>,
    pub pinned: bool,
    pub pinned_counter: i64,
    pub title: String,
    pub title_counter: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineChatMessageProvenance {
    pub chat_id: String,
    pub content: String,
    pub context: Option<String>,
    pub created_at: i64,
    pub legacy_updated_at: i64,
    pub lifecycle_counter: i64,
    pub metadata: Option<String>,
    pub order: i64,
    pub role: String,
}

/// Portable, immutable, reproducible shared migration baseline persisted at
/// `v2/libraries/<library-id>/migrations/sha256-<64-hex>.json`.
///
/// Fields are in strict ascending ASCII order for canonical compact UTF-8 JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MigrationBaseline {
    pub baseline_state_digest: String,
    pub baseline_version: i64,
    pub baseline_writer_id: String,
    pub bookmarks: BTreeMap<String, BaselineBookmarkProvenance>,
    pub books: BTreeMap<String, BaselineBookProvenance>,
    pub chat_messages: BTreeMap<String, BaselineChatMessageProvenance>,
    pub chats: BTreeMap<String, BaselineChatProvenance>,
    pub collection_memberships: BTreeMap<String, BTreeMap<String, BaselineMembershipProvenance>>,
    pub collections: BTreeMap<String, BaselineCollectionProvenance>,
    pub format_version: i64,
    pub highlights: BTreeMap<String, BaselineHighlightProvenance>,
    pub library_id: String,
    pub observed_legacy_states: Vec<String>,
    pub protection_mode: String,
    pub source_coverage: BTreeMap<String, BaselineWriterCoverageWire>,
    pub source_coverage_digest: String,
    pub tombstones: BTreeMap<String, BTreeMap<String, i64>>,
    pub vocab_words: BTreeMap<String, BaselineVocabProvenance>,
}

/// Encoded canonical bytes and verified `ObjectKey::MigrationBaseline`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedMigrationBaseline {
    pub baseline: MigrationBaseline,
    pub baseline_id: Sha256Digest,
    pub object_key: ObjectKey,
    pub bytes: Vec<u8>,
    pub baseline_state: ReplicaState,
}

impl MigrationBaseline {
    pub fn parsed_library_id(&self) -> RecoveryResult<LibraryId> {
        Ok(LibraryId::parse(&self.library_id)?)
    }

    pub fn parsed_baseline_writer_id(&self) -> RecoveryResult<WriterId> {
        Ok(validate_writer_id_canonical(&self.baseline_writer_id)?)
    }

    pub fn parsed_protection_mode(&self) -> RecoveryResult<ProtectionMode> {
        Ok(ProtectionMode::parse(&self.protection_mode)?)
    }

    pub fn parsed_baseline_state_digest(&self) -> RecoveryResult<Sha256Digest> {
        Ok(Sha256Digest::parse_canonical(&self.baseline_state_digest)?)
    }

    /// Reconstruct the exact normalized M2 `ReplicaState` represented by this
    /// shared migration baseline, validating every counter and anchor.
    pub fn to_replica_state(&self) -> RecoveryResult<ReplicaState> {
        let writer = self.parsed_baseline_writer_id()?;
        let mut seen_counters = BTreeSet::new();
        let mut make_author = |raw: i64, field: &'static str| -> RecoveryResult<AuthoringPair> {
            let counter = check_positive_counter(raw, field)?;
            if !seen_counters.insert(counter) {
                return Err(RecoveryError::CorruptState(format!(
                    "duplicate baseline counter {counter} for {field}"
                )));
            }
            AuthoringPair::new(writer, counter).map_err(RecoveryError::Merge)
        };

        let mut state = ReplicaState::new();

        for (book_id, b) in &self.books {
            validate_entity_id("book", book_id)?;
            let format = match b.format.as_str() {
                "epub" => BookFormat::Epub,
                "pdf" => BookFormat::Pdf,
                other => {
                    return Err(RecoveryError::CorruptState(format!(
                        "unsupported book format {other:?} in baseline for {book_id}"
                    )));
                }
            };
            let file_ref = b.file_ref.to_content_ref()?;
            let cover_ref = b
                .cover_ref
                .as_ref()
                .map(BaselineContentRef::to_content_ref)
                .transpose()?;
            let lc_author = make_author(b.lifecycle_counter, "book.lifecycle_counter")?;
            let title_author = make_author(b.title_counter, "book.title_counter")?;
            let author_author = make_author(b.author_counter, "book.author_counter")?;
            let desc_author = make_author(b.description_counter, "book.description_counter")?;
            let genre_author = make_author(b.genre_counter, "book.genre_counter")?;
            let rs_author = make_author(b.reading_state_counter, "book.reading_state_counter")?;

            state.books.insert(
                book_id.clone(),
                BookRecord {
                    id: book_id.clone(),
                    format,
                    file_ref,
                    cover_ref,
                    created_at: b.created_at,
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                    title: single_register(b.title.clone(), title_author)?,
                    author: single_register(b.author.clone(), author_author)?,
                    description: single_register(b.description.clone(), desc_author)?,
                    genre: single_register(b.genre.clone(), genre_author)?,
                },
            );
            state.reading_states.insert(
                book_id.clone(),
                ReadingStateRecord::new(
                    book_id.clone(),
                    single_register(b.reading_position.to_position()?, rs_author)?,
                )?,
            );
        }

        for (hl_id, h) in &self.highlights {
            validate_entity_id("highlight", hl_id)?;
            validate_entity_id("book", &h.book_id)?;
            let lc_author = make_author(h.lifecycle_counter, "highlight.lifecycle_counter")?;
            let color_author = make_author(h.color_counter, "highlight.color_counter")?;
            let note_author = make_author(h.note_counter, "highlight.note_counter")?;
            state.highlights.insert(
                hl_id.clone(),
                HighlightRecord {
                    id: hl_id.clone(),
                    book_id: h.book_id.clone(),
                    cfi_range: h.cfi_range.clone(),
                    text_content: h.text_content.clone(),
                    created_at: Some(h.created_at),
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                    color: single_register(h.color.clone(), color_author)?,
                    note: single_register(h.note.clone(), note_author)?,
                },
            );
        }

        for (bm_id, bm) in &self.bookmarks {
            validate_entity_id("bookmark", bm_id)?;
            validate_entity_id("book", &bm.book_id)?;
            let lc_author = make_author(bm.lifecycle_counter, "bookmark.lifecycle_counter")?;
            let label_author = make_author(bm.label_counter, "bookmark.label_counter")?;
            state.bookmarks.insert(
                bm_id.clone(),
                BookmarkRecord {
                    id: bm_id.clone(),
                    book_id: bm.book_id.clone(),
                    cfi: bm.cfi.clone(),
                    created_at: bm.created_at,
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                    label: single_register(bm.label.clone(), label_author)?,
                },
            );
        }

        for (v_id, v) in &self.vocab_words {
            validate_entity_id("vocab_word", v_id)?;
            validate_entity_id("book", &v.book_id)?;
            if v.review_count < 0 {
                return Err(RecoveryError::Format(FormatError::IntegerOutOfBounds {
                    field: "review_count",
                    detail: "negative review_count".to_string(),
                }));
            }
            let mastery = match v.mastery.as_str() {
                "new" => VocabMastery::New,
                "learning" => VocabMastery::Learning,
                "mastered" => VocabMastery::Mastered,
                other => {
                    return Err(RecoveryError::CorruptState(format!(
                        "invalid baseline vocab mastery {other:?}"
                    )));
                }
            };
            let lc_author = make_author(v.lifecycle_counter, "vocab.lifecycle_counter")?;
            let sched_author = make_author(v.schedule_counter, "vocab.schedule_counter")?;
            state.vocab_words.insert(
                v_id.clone(),
                VocabWordRecord {
                    id: v_id.clone(),
                    book_id: v.book_id.clone(),
                    word: v.word.clone(),
                    definition: v.definition.clone(),
                    context_sentence: v.context_sentence.clone(),
                    context_explanation: v.context_explanation.clone(),
                    cfi: v.cfi.clone(),
                    created_at: v.created_at,
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                    schedule: single_register(
                        VocabSchedule {
                            mastery,
                            next_review_at: v.next_review_at,
                        },
                        sched_author,
                    )?,
                    reviews: ReviewCounter::new(v.review_count as u64),
                },
            );
        }

        for (col_id, c) in &self.collections {
            validate_entity_id("collection", col_id)?;
            let sort_order = i32::try_from(c.sort_order).map_err(|_| {
                RecoveryError::Format(FormatError::IntegerOutOfBounds {
                    field: "sort_order",
                    detail: format!("{} outside i32 range", c.sort_order),
                })
            })?;
            let lc_author = make_author(c.lifecycle_counter, "collection.lifecycle_counter")?;
            let name_author = make_author(c.name_counter, "collection.name_counter")?;
            let order_author = make_author(c.sort_order_counter, "collection.sort_order_counter")?;
            state.collections.insert(
                col_id.clone(),
                CollectionRecord {
                    id: col_id.clone(),
                    created_at: c.created_at,
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                    name: single_register(c.name.clone(), name_author)?,
                    sort_order: single_register(sort_order, order_author)?,
                },
            );
        }

        for (col_id, books) in &self.collection_memberships {
            validate_entity_id("collection", col_id)?;
            let mut book_map = BTreeMap::new();
            for (book_id, m) in books {
                validate_entity_id("book", book_id)?;
                let state_author =
                    make_author(m.state_counter, "collection_membership.state_counter")?;
                book_map.insert(
                    book_id.clone(),
                    CollectionMembershipRecord {
                        collection_id: col_id.clone(),
                        book_id: book_id.clone(),
                        state: single_register(MembershipState::Present, state_author)?,
                    },
                );
            }
            if !book_map.is_empty() {
                state
                    .collection_memberships
                    .insert(col_id.clone(), book_map);
            }
        }

        for (chat_id, ch) in &self.chats {
            validate_entity_id("chat", chat_id)?;
            validate_entity_id("book", &ch.book_id)?;
            let lc_author = make_author(ch.lifecycle_counter, "chat.lifecycle_counter")?;
            let title_author = make_author(ch.title_counter, "chat.title_counter")?;
            let pinned_author = make_author(ch.pinned_counter, "chat.pinned_counter")?;
            state.chats.insert(
                chat_id.clone(),
                ChatRecord {
                    id: chat_id.clone(),
                    book_id: ch.book_id.clone(),
                    model: ch.model.clone(),
                    metadata: ch.metadata.clone(),
                    created_at: ch.created_at,
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                    title: single_register(ch.title.clone(), title_author)?,
                    pinned: single_register(ch.pinned, pinned_author)?,
                },
            );
        }

        for (msg_id, msg) in &self.chat_messages {
            validate_entity_id("chat_message", msg_id)?;
            validate_entity_id("chat", &msg.chat_id)?;
            let order = check_positive_counter(msg.order, "chat_message.order")?;
            let lc_author = make_author(msg.lifecycle_counter, "chat_message.lifecycle_counter")?;
            state.chat_messages.insert(
                msg_id.clone(),
                ChatMessageRecord {
                    id: msg_id.clone(),
                    chat_id: msg.chat_id.clone(),
                    role: msg.role.clone(),
                    content: msg.content.clone(),
                    context: msg.context.clone(),
                    metadata: msg.metadata.clone(),
                    order,
                    created_at: msg.created_at,
                    lifecycle: single_register(LifecycleState::alive(), lc_author)?,
                },
            );
        }

        state.normalize()?;
        validate_merged_state_wire_invariants(&state)?;
        Ok(state)
    }

    /// Check whether a specific `(entity, entity_id, field, canonical_value,
    /// updated_at, device_id_hash)` tuple was genuinely observed during legacy
    /// snapshot/event replay when constructing this baseline.
    ///
    /// Replaces coarse per-device max-timestamp checks so an unlogged local
    /// edit on one entity is never silently discarded just because the same
    /// device later logged an unrelated event.
    #[allow(clippy::too_many_arguments)]
    pub fn is_observed_legacy_state(
        &self,
        entity: &str,
        entity_id: &str,
        field: &str,
        canonical_value: &str,
        updated_at: i64,
        updated_by_device: &str,
        local_device_id_hash: Option<&str>,
    ) -> bool {
        let stamp_hash = if updated_by_device == PRE_SYNC_DEVICE_SENTINEL {
            let Some(local_hash) = local_device_id_hash else {
                return false;
            };
            local_hash.to_string()
        } else {
            hash_legacy_device_id(updated_by_device).as_prefixed_str()
        };
        let exact = compute_observed_legacy_state_hash(
            entity,
            entity_id,
            field,
            canonical_value,
            updated_at,
            &stamp_hash,
        );
        self.observed_legacy_states.binary_search(&exact).is_ok()
    }

    pub fn tombstone_ts(&self, entity: &str, id: &str) -> Option<i64> {
        self.tombstones.get(entity)?.get(id).copied()
    }
}

pub(crate) fn compute_observed_legacy_state_hash(
    entity: &str,
    entity_id: &str,
    field: &str,
    canonical_value: &str,
    updated_at: i64,
    device_id_hash: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"quill-legacy-observed-v1:");
    hasher.update(entity.as_bytes());
    hasher.update(b"\x00");
    hasher.update(entity_id.as_bytes());
    hasher.update(b"\x00");
    hasher.update(field.as_bytes());
    hasher.update(b"\x00");
    hasher.update(canonical_value.as_bytes());
    hasher.update(b"\x00");
    hasher.update(updated_at.to_be_bytes());
    hasher.update(b"\x00");
    hasher.update(device_id_hash.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

pub(crate) fn canonical_reading_position_value(
    status: &str,
    progress: i32,
    locator: Option<&str>,
) -> String {
    format!(
        "{}|{}|{}",
        status.to_ascii_lowercase(),
        progress,
        locator.unwrap_or("")
    )
}

pub(crate) fn canonical_vocab_schedule_value(
    mastery: &str,
    next_review_at: Option<i64>,
    review_count: i64,
) -> String {
    format!(
        "{}|{}|{}",
        mastery.to_ascii_lowercase(),
        next_review_at.map(|v| v.to_string()).unwrap_or_default(),
        review_count
    )
}

fn single_register<T: Clone + Eq>(
    value: T,
    author: AuthoringPair,
) -> RecoveryResult<FieldRegister<T>> {
    let candidate = FieldCandidate::new(value, author, VersionVector::new())?;
    FieldRegister::from_candidate(candidate).map_err(RecoveryError::Merge)
}

fn check_positive_counter(raw: i64, field: &'static str) -> RecoveryResult<u64> {
    if raw <= 0 {
        return Err(RecoveryError::Format(FormatError::NonPositiveValue { field }));
    }
    let val = raw as u64;
    if val > MAX_WIRE_INT {
        return Err(RecoveryError::Format(FormatError::IntegerOutOfBounds {
            field,
            detail: format!("{val} exceeds MAX_WIRE_INT"),
        }));
    }
    Ok(val)
}

fn hash_legacy_device_opt(raw: &str) -> Option<String> {
    if raw == PRE_SYNC_DEVICE_SENTINEL || raw.trim().is_empty() {
        None
    } else {
        Some(hash_legacy_device_id(raw).as_prefixed_str())
    }
}

pub fn compute_source_coverage_digest(
    coverage: &BTreeMap<String, BaselineWriterCoverageWire>,
) -> RecoveryResult<Sha256Digest> {
    let bytes = serde_json::to_vec(coverage)
        .map_err(|e| RecoveryError::CorruptState(format!("encode source_coverage: {e}")))?;
    Ok(Sha256Digest::from_bytes(&bytes))
}

#[allow(clippy::too_many_arguments)]
fn derive_deterministic_baseline_writer_id(
    library_id: &LibraryId,
    coverage_digest: &Sha256Digest,
    books: &BTreeMap<String, BaselineBookProvenance>,
    highlights: &BTreeMap<String, BaselineHighlightProvenance>,
    bookmarks: &BTreeMap<String, BaselineBookmarkProvenance>,
    vocab_words: &BTreeMap<String, BaselineVocabProvenance>,
    collections: &BTreeMap<String, BaselineCollectionProvenance>,
    memberships: &BTreeMap<String, BTreeMap<String, BaselineMembershipProvenance>>,
    chats: &BTreeMap<String, BaselineChatProvenance>,
    chat_messages: &BTreeMap<String, BaselineChatMessageProvenance>,
    tombstones: &BTreeMap<String, BTreeMap<String, i64>>,
) -> RecoveryResult<WriterId> {
    let mut hasher = Sha256::new();
    hasher.update(b"quill-migration-baseline-writer-v1:");
    hasher.update(library_id.as_str().as_bytes());
    hasher.update(b":");
    hasher.update(coverage_digest.as_bytes());
    let feed = |h: &mut Sha256, tag: &[u8], val: Vec<u8>| {
        h.update(tag);
        h.update((val.len() as u64).to_be_bytes());
        h.update(&val);
    };
    feed(
        &mut hasher,
        b"books",
        serde_json::to_vec(books).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"highlights",
        serde_json::to_vec(highlights).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"bookmarks",
        serde_json::to_vec(bookmarks).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"vocab_words",
        serde_json::to_vec(vocab_words).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"collections",
        serde_json::to_vec(collections).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"memberships",
        serde_json::to_vec(memberships).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"chats",
        serde_json::to_vec(chats).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"chat_messages",
        serde_json::to_vec(chat_messages)
            .map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );
    feed(
        &mut hasher,
        b"tombstones",
        serde_json::to_vec(tombstones).map_err(|e| RecoveryError::CorruptState(e.to_string()))?,
    );

    let hash = hasher.finalize();
    let mut uuid_bytes = [0u8; 16];
    uuid_bytes.copy_from_slice(&hash[..16]);
    // Set RFC 4122 version 4 and variant bits for canonical lowercase UUID form.
    uuid_bytes[6] = (uuid_bytes[6] & 0x0f) | 0x40;
    uuid_bytes[8] = (uuid_bytes[8] & 0x3f) | 0x80;
    Ok(WriterId::from_uuid(Uuid::from_bytes(uuid_bytes)))
}

/// Build a reproducible, content-addressed `MigrationBaseline` from a verified
/// `MaterializedLibrary` (plus optional per-writer legacy coverage and fallback
/// local asset references when a book's bytes were verified locally).
pub fn build_migration_baseline(
    library_id: &LibraryId,
    protection_mode: ProtectionMode,
    runtime_mode: PublicationRuntimeMode,
    library: &MaterializedLibrary,
    writer_coverage: &BTreeMap<String, LegacyWriterCoverage>,
    fallback_book_assets: &BTreeMap<String, (ContentRef, Option<ContentRef>)>,
) -> RecoveryResult<EncodedMigrationBaseline> {
    validate_protection_mode_for_runtime(protection_mode, runtime_mode)?;

    let mut source_coverage = BTreeMap::new();
    for (k, cov) in writer_coverage {
        let wire = BaselineWriterCoverageWire::from_coverage(cov)?;
        source_coverage.insert(k.clone(), wire);
    }
    let source_coverage_digest = compute_source_coverage_digest(&source_coverage)?;

    let mut next_counter = 0i64;
    let mut alloc = || -> RecoveryResult<i64> {
        next_counter = next_counter
            .checked_add(1)
            .ok_or_else(|| RecoveryError::CorruptState("baseline counter overflow".into()))?;
        Ok(next_counter)
    };

    let mut books = BTreeMap::new();
    for (book_id, b) in &library.books {
        validate_entity_id("book", book_id)?;
        let Some(fmt) = b.format else {
            return Err(RecoveryError::CorruptState(format!(
                "book {book_id} has unsupported format {:?}",
                b.format_raw
            )));
        };
        let (file_ref, cover_ref) = match &b.file_asset {
            VerifiedAssetState::Verified { content_ref, .. } => {
                let cov = match b.cover_asset.as_ref() {
                    Some(VerifiedAssetState::Verified { content_ref, .. }) => {
                        Some(content_ref.clone())
                    }
                    _ => fallback_book_assets
                        .get(book_id)
                        .and_then(|(_, c)| c.clone()),
                };
                (content_ref.clone(), cov)
            }
            _ => {
                let Some((f, c)) = fallback_book_assets.get(book_id) else {
                    return Err(RecoveryError::UnresolvedOriginals {
                        detail: format!("book {book_id} has no verified file bytes for baseline"),
                    });
                };
                let cov = match b.cover_asset.as_ref() {
                    Some(VerifiedAssetState::Verified { content_ref, .. }) => {
                        Some(content_ref.clone())
                    }
                    _ => c.clone(),
                };
                (f.clone(), cov)
            }
        };

        let reading_position = b.normalized_reading_position()?;
        let lifecycle_counter = alloc()?;
        let title_counter = alloc()?;
        let author_counter = alloc()?;
        let description_counter = alloc()?;
        let genre_counter = alloc()?;
        let reading_state_counter = alloc()?;

        books.insert(
            book_id.clone(),
            BaselineBookProvenance {
                author: b.author.clone(),
                author_counter,
                cover_ref: cover_ref
                    .as_ref()
                    .map(BaselineContentRef::from_content_ref)
                    .transpose()?,
                created_at: b.created_at,
                description: b.description.clone(),
                description_counter,
                file_ref: BaselineContentRef::from_content_ref(&file_ref)?,
                format: fmt.as_str().to_string(),
                genre: b.genre.clone(),
                genre_counter,
                legacy_updated_at: b.updated_at,
                legacy_updated_by_device_hash: hash_legacy_device_opt(&b.updated_by_device),
                lifecycle_counter,
                reading_position: BaselineReadingPosition::from_position(&reading_position),
                reading_state_counter,
                title: b.title.clone(),
                title_counter,
            },
        );
    }

    let mut highlights = BTreeMap::new();
    for (hl_id, h) in &library.highlights {
        validate_entity_id("highlight", hl_id)?;
        validate_entity_id("book", &h.book_id)?;
        let lifecycle_counter = alloc()?;
        let color_counter = alloc()?;
        let note_counter = alloc()?;
        highlights.insert(
            hl_id.clone(),
            BaselineHighlightProvenance {
                book_id: h.book_id.clone(),
                cfi_range: h.cfi_range.clone(),
                color: h.color.clone(),
                color_counter,
                created_at: h.created_at,
                legacy_updated_at: h.updated_at,
                legacy_updated_by_device_hash: hash_legacy_device_opt(&h.updated_by_device),
                lifecycle_counter,
                note: h.note.clone(),
                note_counter,
                text_content: h.text_content.clone(),
            },
        );
    }

    let mut bookmarks = BTreeMap::new();
    for (bm_id, bm) in &library.bookmarks {
        validate_entity_id("bookmark", bm_id)?;
        validate_entity_id("book", &bm.book_id)?;
        let lifecycle_counter = alloc()?;
        let label_counter = alloc()?;
        bookmarks.insert(
            bm_id.clone(),
            BaselineBookmarkProvenance {
                book_id: bm.book_id.clone(),
                cfi: bm.cfi.clone(),
                created_at: bm.created_at,
                label: bm.label.clone(),
                label_counter,
                legacy_updated_at: bm.updated_at,
                lifecycle_counter,
            },
        );
    }

    let mut vocab_words = BTreeMap::new();
    for (v_id, v) in &library.vocab_words {
        validate_entity_id("vocab_word", v_id)?;
        validate_entity_id("book", &v.book_id)?;
        if v.review_count < 0 {
            return Err(RecoveryError::Format(FormatError::IntegerOutOfBounds {
                field: "review_count",
                detail: "negative review_count".to_string(),
            }));
        }
        let lifecycle_counter = alloc()?;
        let schedule_counter = alloc()?;
        vocab_words.insert(
            v_id.clone(),
            BaselineVocabProvenance {
                book_id: v.book_id.clone(),
                cfi: v.cfi.clone(),
                context_explanation: v.context_explanation.clone(),
                context_sentence: v.context_sentence.clone(),
                created_at: v.created_at,
                definition: v.definition.clone(),
                legacy_updated_at: v.updated_at,
                legacy_updated_by_device_hash: hash_legacy_device_opt(&v.updated_by_device),
                lifecycle_counter,
                mastery: v.mastery.clone(),
                next_review_at: v.next_review_at,
                review_count: v.review_count,
                schedule_counter,
                word: v.word.clone(),
            },
        );
    }

    let mut collections = BTreeMap::new();
    for (col_id, c) in &library.collections {
        validate_entity_id("collection", col_id)?;
        let lifecycle_counter = alloc()?;
        let name_counter = alloc()?;
        let sort_order_counter = alloc()?;
        collections.insert(
            col_id.clone(),
            BaselineCollectionProvenance {
                created_at: c.created_at,
                legacy_updated_at: c.updated_at,
                legacy_updated_by_device_hash: hash_legacy_device_opt(&c.updated_by_device),
                lifecycle_counter,
                name: c.name.clone(),
                name_counter,
                sort_order: i64::from(c.sort_order),
                sort_order_counter,
            },
        );
    }

    let mut collection_memberships: BTreeMap<String, BTreeMap<String, BaselineMembershipProvenance>> =
        BTreeMap::new();
    for ((col_id, book_id), m) in &library.memberships {
        validate_entity_id("collection", col_id)?;
        validate_entity_id("book", book_id)?;
        let state_counter = alloc()?;
        collection_memberships
            .entry(col_id.clone())
            .or_default()
            .insert(
                book_id.clone(),
                BaselineMembershipProvenance {
                    created_at: m.created_at,
                    legacy_updated_at: m.updated_at,
                    legacy_updated_by_device_hash: hash_legacy_device_opt(&m.updated_by_device),
                    state_counter,
                },
            );
    }

    let mut chats = BTreeMap::new();
    for (chat_id, ch) in &library.chats {
        validate_entity_id("chat", chat_id)?;
        validate_entity_id("book", &ch.book_id)?;
        let lifecycle_counter = alloc()?;
        let title_counter = alloc()?;
        let pinned_counter = alloc()?;
        chats.insert(
            chat_id.clone(),
            BaselineChatProvenance {
                book_id: ch.book_id.clone(),
                created_at: ch.created_at,
                legacy_updated_at: ch.updated_at,
                legacy_updated_by_device_hash: hash_legacy_device_opt(&ch.updated_by_device),
                lifecycle_counter,
                metadata: ch.metadata.clone(),
                model: ch.model.clone(),
                pinned: ch.pinned,
                pinned_counter,
                title: ch.title.clone(),
                title_counter,
            },
        );
    }

    // Assign deterministic per-chat message order (created_at ASC, id ASC).
    let mut msgs_by_chat: BTreeMap<String, Vec<&super::inventory::MaterializedChatMessage>> =
        BTreeMap::new();
    for msg in library.chat_messages.values() {
        msgs_by_chat
            .entry(msg.chat_id.clone())
            .or_default()
            .push(msg);
    }
    let mut chat_messages = BTreeMap::new();
    for list in msgs_by_chat.values_mut() {
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        for (idx, msg) in list.iter().enumerate() {
            validate_entity_id("chat_message", &msg.id)?;
            validate_entity_id("chat", &msg.chat_id)?;
            let lifecycle_counter = alloc()?;
            let order = i64::try_from(idx + 1).map_err(|_| {
                RecoveryError::CorruptState("chat message order overflow".to_string())
            })?;
            chat_messages.insert(
                msg.id.clone(),
                BaselineChatMessageProvenance {
                    chat_id: msg.chat_id.clone(),
                    content: msg.content.clone(),
                    context: msg.context.clone(),
                    created_at: msg.created_at,
                    legacy_updated_at: msg.updated_at,
                    lifecycle_counter,
                    metadata: msg.metadata.clone(),
                    order,
                    role: msg.role.clone(),
                },
            );
        }
    }

    let mut tombstones = BTreeMap::new();
    for (entity, ids) in &library.tombstones {
        if !ids.is_empty() {
            tombstones.insert(entity.clone(), ids.clone());
        }
    }

    let mut observed_legacy_states: Vec<String> = library
        .observed_legacy_states
        .iter()
        .cloned()
        .collect();
    observed_legacy_states.sort();
    observed_legacy_states.dedup();

    let baseline_writer_id = derive_deterministic_baseline_writer_id(
        library_id,
        &source_coverage_digest,
        &books,
        &highlights,
        &bookmarks,
        &vocab_words,
        &collections,
        &collection_memberships,
        &chats,
        &chat_messages,
        &tombstones,
    )?;

    let mut baseline = MigrationBaseline {
        baseline_state_digest: Sha256Digest::from_bytes(b"pending").as_prefixed_str(),
        baseline_version: i64::from(MIGRATION_BASELINE_VERSION),
        baseline_writer_id: baseline_writer_id.to_string(),
        bookmarks,
        books,
        chat_messages,
        chats,
        collection_memberships,
        collections,
        format_version: i64::from(FORMAT_VERSION),
        highlights,
        library_id: library_id.as_str().to_string(),
        observed_legacy_states,
        protection_mode: protection_mode.as_str().to_string(),
        source_coverage,
        source_coverage_digest: source_coverage_digest.as_prefixed_str(),
        tombstones,
        vocab_words,
    };

    let baseline_state = baseline.to_replica_state()?;
    let state_fp = compute_state_fingerprint(&baseline_state)?;
    baseline.baseline_state_digest = state_fp.as_prefixed_str();

    encode_migration_baseline(baseline, runtime_mode)
}

/// Encode a validated `MigrationBaseline` into canonical compact sorted-key
/// UTF-8 JSON and compute its content-addressed `ObjectKey::MigrationBaseline`.
pub fn encode_migration_baseline(
    baseline: MigrationBaseline,
    runtime_mode: PublicationRuntimeMode,
) -> RecoveryResult<EncodedMigrationBaseline> {
    let mode = baseline.parsed_protection_mode()?;
    validate_protection_mode_for_runtime(mode, runtime_mode)?;
    let library_id = baseline.parsed_library_id()?;
    let baseline_state = baseline.to_replica_state()?;
    let expected_state_fp = compute_state_fingerprint(&baseline_state)?;
    if baseline.parsed_baseline_state_digest()? != expected_state_fp {
        return Err(RecoveryError::CorruptState(
            "baseline_state_digest does not match reconstructed ReplicaState".to_string(),
        ));
    }
    let bytes = serde_json::to_vec(&baseline)
        .map_err(|e| RecoveryError::CorruptState(format!("encode migration baseline: {e}")))?;
    let baseline_id = Sha256Digest::from_bytes(&bytes);
    let object_key = ObjectKey::migration_baseline(library_id, baseline_id.clone());

    // Self-verify round-trip through strict fail-closed decoder.
    let decoded = decode_migration_baseline(
        &baseline.parsed_library_id()?,
        runtime_mode,
        &object_key,
        &bytes,
    )?;
    debug_assert_eq!(decoded, baseline);

    Ok(EncodedMigrationBaseline {
        baseline,
        baseline_id,
        object_key,
        bytes,
        baseline_state,
    })
}

/// Strictly verify and decode a `MigrationBaseline` object from raw bytes.
///
/// Fails closed on:
/// - wrong object key kind, cross-library key, or SHA-256 mismatch against key,
/// - unsupported `format_version` or `protection_mode`,
/// - draft mode outside `PublicationRuntimeMode::OfflineSimulator`,
/// - malformed JSON, duplicate keys, floats, out-of-bounds integers, unknown
///   fields, invalid wire IDs, duplicate counters, or digest mismatches.
pub fn decode_migration_baseline(
    expected_library: &LibraryId,
    runtime_mode: PublicationRuntimeMode,
    object_key: &ObjectKey,
    bytes: &[u8],
) -> RecoveryResult<MigrationBaseline> {
    let ObjectKey::MigrationBaseline {
        library_id: key_lib,
        digest: key_digest,
    } = object_key
    else {
        return Err(RecoveryError::Format(FormatError::MisplacedObject {
            expected_key: format!("v2/libraries/{}/migrations/sha256-<hex>.json", expected_library.as_str()),
            actual_key: object_key.as_str(),
        }));
    };
    if key_lib != expected_library {
        return Err(RecoveryError::Format(FormatError::CrossLibraryObject {
            expected: expected_library.as_str().to_string(),
            actual: key_lib.as_str().to_string(),
            object_key: object_key.as_str(),
        }));
    }

    let actual_digest = Sha256Digest::from_bytes(bytes);
    if actual_digest != *key_digest {
        return Err(RecoveryError::Format(FormatError::DigestMismatch {
            object_key: object_key.as_str(),
            expected: key_digest.as_prefixed_str(),
            actual: actual_digest.as_prefixed_str(),
        }));
    }

    let root = parse_strict_json_object(bytes)?;
    probe_strict_header(&root)?;
    let baseline: MigrationBaseline = deserialize_strict(root)?;

    if baseline.format_version != i64::from(FORMAT_VERSION) {
        return Err(RecoveryError::Format(FormatError::UnsupportedFormatVersion {
            version: baseline.format_version,
        }));
    }
    let mode = baseline.parsed_protection_mode()?;
    validate_protection_mode_for_runtime(mode, runtime_mode)?;

    if baseline.baseline_version != i64::from(MIGRATION_BASELINE_VERSION) {
        return Err(RecoveryError::CorruptState(format!(
            "unsupported migration baseline_version {}",
            baseline.baseline_version
        )));
    }

    let payload_lib = baseline.parsed_library_id()?;
    if payload_lib != *expected_library {
        return Err(RecoveryError::Format(FormatError::CrossLibraryObject {
            expected: expected_library.as_str().to_string(),
            actual: payload_lib.as_str().to_string(),
            object_key: object_key.as_str(),
        }));
    }

    for (key_hash, cov) in &baseline.source_coverage {
        let _ = cov.to_coverage()?;
        if key_hash != &cov.device_id_hash {
            return Err(RecoveryError::CorruptState(
                "source_coverage map key does not match device_id_hash".to_string(),
            ));
        }
    }
    let expected_cov_digest = compute_source_coverage_digest(&baseline.source_coverage)?;
    if Sha256Digest::parse_canonical(&baseline.source_coverage_digest)? != expected_cov_digest {
        return Err(RecoveryError::CorruptState(
            "source_coverage_digest does not match source_coverage".to_string(),
        ));
    }

    // Validate every tombstone entity tag, ID, non-negative timestamp, and
    // verify no alive baseline entity contradicts a baseline tombstone.
    const ALLOWED_TOMBSTONE_ENTITIES: &[&str] = &[
        "book",
        "highlight",
        "bookmark",
        "vocab",
        "collection",
        "collection_book",
        "chat",
        "chat_message",
    ];
    for (entity, ids) in &baseline.tombstones {
        if !ALLOWED_TOMBSTONE_ENTITIES.contains(&entity.as_str()) {
            return Err(RecoveryError::CorruptState(format!(
                "unknown tombstone entity kind {entity:?} in migration baseline"
            )));
        }
        for (raw_id, &ts) in ids {
            if ts < 0 {
                return Err(RecoveryError::Format(FormatError::IntegerOutOfBounds {
                    field: "tombstone.ts",
                    detail: format!("negative tombstone timestamp {ts}"),
                }));
            }
            if entity == "collection_book" {
                let Some((col, book)) = raw_id.split_once(':') else {
                    return Err(RecoveryError::Format(FormatError::InvalidEntityId {
                        kind: "collection_book_tombstone",
                        raw: raw_id.clone(),
                    }));
                };
                validate_entity_id("collection", col)?;
                validate_entity_id("book", book)?;
                if baseline
                    .collection_memberships
                    .get(col)
                    .is_some_and(|m| m.contains_key(book))
                {
                    return Err(RecoveryError::CorruptState(format!(
                        "baseline membership {raw_id} is both alive and tombstoned"
                    )));
                }
            } else {
                validate_entity_id("tombstone", raw_id)?;
                let contradicts_alive = match entity.as_str() {
                    "book" => baseline.books.contains_key(raw_id),
                    "highlight" => baseline.highlights.contains_key(raw_id),
                    "bookmark" => baseline.bookmarks.contains_key(raw_id),
                    "vocab" => baseline.vocab_words.contains_key(raw_id),
                    "collection" => baseline.collections.contains_key(raw_id),
                    "chat" => baseline.chats.contains_key(raw_id),
                    "chat_message" => baseline.chat_messages.contains_key(raw_id),
                    _ => false,
                };
                if contradicts_alive {
                    return Err(RecoveryError::CorruptState(format!(
                        "baseline {entity} {raw_id} is both alive and tombstoned"
                    )));
                }
            }
        }
    }

    // Validate `observed_legacy_states` are canonical sorted unique SHA-256 digests.
    let mut prev_obs: Option<&str> = None;
    for digest in &baseline.observed_legacy_states {
        let _ = Sha256Digest::parse_canonical(digest)?;
        if let Some(prev) = prev_obs {
            if prev >= digest.as_str() {
                return Err(RecoveryError::CorruptState(
                    "observed_legacy_states must be strictly sorted and unique".to_string(),
                ));
            }
        }
        prev_obs = Some(digest.as_str());
    }

    // Validate parent references inside baseline (no orphan children).
    for (hl_id, h) in &baseline.highlights {
        if !baseline.books.contains_key(&h.book_id) {
            return Err(RecoveryError::CorruptState(format!(
                "baseline highlight {hl_id} references missing book {}",
                h.book_id
            )));
        }
    }
    for (bm_id, bm) in &baseline.bookmarks {
        if !baseline.books.contains_key(&bm.book_id) {
            return Err(RecoveryError::CorruptState(format!(
                "baseline bookmark {bm_id} references missing book {}",
                bm.book_id
            )));
        }
    }
    for (v_id, v) in &baseline.vocab_words {
        if !baseline.books.contains_key(&v.book_id) {
            return Err(RecoveryError::CorruptState(format!(
                "baseline vocab {v_id} references missing book {}",
                v.book_id
            )));
        }
    }
    for (col_id, books) in &baseline.collection_memberships {
        if !baseline.collections.contains_key(col_id) {
            return Err(RecoveryError::CorruptState(format!(
                "baseline collection membership references missing collection {col_id}"
            )));
        }
        for book_id in books.keys() {
            if !baseline.books.contains_key(book_id) {
                return Err(RecoveryError::CorruptState(format!(
                    "baseline collection membership references missing book {book_id}"
                )));
            }
        }
    }
    for (ch_id, ch) in &baseline.chats {
        if !baseline.books.contains_key(&ch.book_id) {
            return Err(RecoveryError::CorruptState(format!(
                "baseline chat {ch_id} references missing book {}",
                ch.book_id
            )));
        }
    }
    for (msg_id, msg) in &baseline.chat_messages {
        if !baseline.chats.contains_key(&msg.chat_id) {
            return Err(RecoveryError::CorruptState(format!(
                "baseline chat_message {msg_id} references missing chat {}",
                msg.chat_id
            )));
        }
    }

    for b in baseline.books.values() {
        if let Some(ref h) = b.legacy_updated_by_device_hash {
            let _ = Sha256Digest::parse_canonical(h)?;
        }
    }
    for h in baseline.highlights.values() {
        if let Some(ref d) = h.legacy_updated_by_device_hash {
            let _ = Sha256Digest::parse_canonical(d)?;
        }
    }
    for v in baseline.vocab_words.values() {
        if let Some(ref d) = v.legacy_updated_by_device_hash {
            let _ = Sha256Digest::parse_canonical(d)?;
        }
    }
    for c in baseline.collections.values() {
        if let Some(ref d) = c.legacy_updated_by_device_hash {
            let _ = Sha256Digest::parse_canonical(d)?;
        }
    }
    for map in baseline.collection_memberships.values() {
        for m in map.values() {
            if let Some(ref d) = m.legacy_updated_by_device_hash {
                let _ = Sha256Digest::parse_canonical(d)?;
            }
        }
    }
    for ch in baseline.chats.values() {
        if let Some(ref d) = ch.legacy_updated_by_device_hash {
            let _ = Sha256Digest::parse_canonical(d)?;
        }
    }

    // Recompute and verify deterministic `baseline_writer_id` against actual provenance!
    let expected_writer = derive_deterministic_baseline_writer_id(
        &payload_lib,
        &expected_cov_digest,
        &baseline.books,
        &baseline.highlights,
        &baseline.bookmarks,
        &baseline.vocab_words,
        &baseline.collections,
        &baseline.collection_memberships,
        &baseline.chats,
        &baseline.chat_messages,
        &baseline.tombstones,
    )?;
    if baseline.parsed_baseline_writer_id()? != expected_writer {
        return Err(RecoveryError::CorruptState(format!(
            "baseline_writer_id mismatch at {}: expected {}, got {}",
            object_key, expected_writer, baseline.baseline_writer_id
        )));
    }

    // Reconstruct and verify exact `baseline_state_digest`.
    let reconstructed = baseline.to_replica_state()?;
    let actual_state_fp = compute_state_fingerprint(&reconstructed)?;
    if baseline.parsed_baseline_state_digest()? != actual_state_fp {
        return Err(RecoveryError::CorruptState(format!(
            "baseline_state_digest mismatch at {}: expected {}, reconstructed {}",
            object_key, baseline.baseline_state_digest, actual_state_fp
        )));
    }

    Ok(baseline)
}

// -----------------------------------------------------------------------------
// Remote baseline discovery & authority verification (NEVER picks by list order)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRemoteBaselineCandidate {
    pub object_key: ObjectKey,
    pub baseline_id: Sha256Digest,
    pub raw_bytes: Vec<u8>,
    pub baseline: MigrationBaseline,
    pub baseline_state: ReplicaState,
    /// True when at least one verified remote writer manifest's `ReplicaState`
    /// references `baseline.baseline_writer_id` (or the baseline is empty and
    /// remote writers reference no unlisted synthetic writer).
    pub referenced_by_remote_writers: bool,
    /// True when `baseline_state` merges with `remote_state` with zero anchor
    /// or wire-invariant conflicts.
    pub compatible_with_remote_state: bool,
    pub compatibility_error: Option<String>,
}

/// Authority-verified result of discovering shared migration baselines under
/// `v2/libraries/<library-id>/migrations/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteBaselineDiscovery {
    /// Zero migration baselines exist AND remote writers show no missing
    /// synthetic baseline writer.
    None,
    /// Zero migration baselines are visible under `migrations/`, YET remote
    /// writer state references authoring writer UUID(s) absent from `writers/`
    /// (strong evidence of a missing or delayed baseline object).
    MissingOrDelayed {
        suspected_baseline_writers: Vec<WriterId>,
    },
    /// Exactly one verified baseline exists and is compatible with remote state.
    SingleVerified {
        candidate: Box<VerifiedRemoteBaselineCandidate>,
    },
    /// Exactly one verified baseline exists, but it is incompatible with remote
    /// writer state (anchor mismatch or wire conflict).
    IncompatibleWithRemote {
        candidate: Box<VerifiedRemoteBaselineCandidate>,
        reason: String,
    },
    /// Two or more distinct verified baselines exist under `migrations/`.
    /// Automatic selection is skipped (never picks by list order!).
    MultipleIncompatible {
        candidates: Vec<VerifiedRemoteBaselineCandidate>,
    },
    /// At least one object under `migrations/` failed strict verification,
    /// header/mode validation, or could not be fetched reliably.
    Unverifiable {
        object_key: ObjectKey,
        reason: String,
    },
}

/// Collect every `WriterId` that authored any surviving candidate or review
/// increment inside `state`.
pub(crate) fn collect_authored_writers(state: &ReplicaState) -> BTreeSet<WriterId> {
    fn add_reg<T: Clone + Eq>(writers: &mut BTreeSet<WriterId>, reg: &FieldRegister<T>) {
        for c in reg.candidates() {
            writers.insert(c.author.writer);
        }
    }
    let mut writers = BTreeSet::new();
    for b in state.books.values() {
        add_reg(&mut writers, &b.lifecycle);
        add_reg(&mut writers, &b.title);
        add_reg(&mut writers, &b.author);
        add_reg(&mut writers, &b.description);
        add_reg(&mut writers, &b.genre);
    }
    for rs in state.reading_states.values() {
        add_reg(&mut writers, &rs.position);
    }
    for h in state.highlights.values() {
        add_reg(&mut writers, &h.lifecycle);
        add_reg(&mut writers, &h.color);
        add_reg(&mut writers, &h.note);
    }
    for bm in state.bookmarks.values() {
        add_reg(&mut writers, &bm.lifecycle);
        add_reg(&mut writers, &bm.label);
    }
    for v in state.vocab_words.values() {
        add_reg(&mut writers, &v.lifecycle);
        add_reg(&mut writers, &v.schedule);
        for w in v.reviews.writer_increments.keys() {
            writers.insert(*w);
        }
    }
    for c in state.collections.values() {
        add_reg(&mut writers, &c.lifecycle);
        add_reg(&mut writers, &c.name);
        add_reg(&mut writers, &c.sort_order);
    }
    for map in state.collection_memberships.values() {
        for m in map.values() {
            add_reg(&mut writers, &m.state);
        }
    }
    for ch in state.chats.values() {
        add_reg(&mut writers, &ch.lifecycle);
        add_reg(&mut writers, &ch.title);
        add_reg(&mut writers, &ch.pinned);
    }
    for msg in state.chat_messages.values() {
        add_reg(&mut writers, &msg.lifecycle);
    }
    writers
}

/// Also collect every `WriterId` mentioned inside `supersedes` version vectors
/// across `state` (so even if EVERY baseline field was later superseded by a
/// device edit, we still recognize `baseline_writer_id` as referenced by remote
/// writers!).
pub(crate) fn collect_referenced_writers(state: &ReplicaState) -> BTreeSet<WriterId> {
    let mut writers = collect_authored_writers(state);
    let mut scan_vv = |vv: &VersionVector| {
        for w in vv.entries().keys() {
            writers.insert(*w);
        }
    };
    for b in state.books.values() {
        for c in b.lifecycle.candidates() {
            scan_vv(&c.supersedes);
            for vv in c.value.carried_fields().values() {
                scan_vv(vv);
            }
        }
        for c in b.title.candidates() {
            scan_vv(&c.supersedes);
        }
        for c in b.author.candidates() {
            scan_vv(&c.supersedes);
        }
        for c in b.description.candidates() {
            scan_vv(&c.supersedes);
        }
        for c in b.genre.candidates() {
            scan_vv(&c.supersedes);
        }
    }
    for rs in state.reading_states.values() {
        for c in rs.position.candidates() {
            scan_vv(&c.supersedes);
        }
    }
    for h in state.highlights.values() {
        for c in h.lifecycle.candidates() {
            scan_vv(&c.supersedes);
            for vv in c.value.carried_fields().values() {
                scan_vv(vv);
            }
        }
        for c in h.color.candidates() {
            scan_vv(&c.supersedes);
        }
        for c in h.note.candidates() {
            scan_vv(&c.supersedes);
        }
    }
    for bm in state.bookmarks.values() {
        for c in bm.lifecycle.candidates() {
            scan_vv(&c.supersedes);
        }
        for c in bm.label.candidates() {
            scan_vv(&c.supersedes);
        }
    }
    for v in state.vocab_words.values() {
        for c in v.lifecycle.candidates() {
            scan_vv(&c.supersedes);
        }
        for c in v.schedule.candidates() {
            scan_vv(&c.supersedes);
        }
    }
    for c in state.collections.values() {
        for cand in c.lifecycle.candidates() {
            scan_vv(&cand.supersedes);
        }
        for cand in c.name.candidates() {
            scan_vv(&cand.supersedes);
        }
        for cand in c.sort_order.candidates() {
            scan_vv(&cand.supersedes);
        }
    }
    for map in state.collection_memberships.values() {
        for m in map.values() {
            for cand in m.state.candidates() {
                scan_vv(&cand.supersedes);
            }
        }
    }
    for ch in state.chats.values() {
        for cand in ch.lifecycle.candidates() {
            scan_vv(&cand.supersedes);
        }
        for cand in ch.title.candidates() {
            scan_vv(&cand.supersedes);
        }
        for cand in ch.pinned.candidates() {
            scan_vv(&cand.supersedes);
        }
    }
    for msg in state.chat_messages.values() {
        for cand in msg.lifecycle.candidates() {
            scan_vv(&cand.supersedes);
        }
    }
    writers
}

/// Discover and strictly verify all migration baseline objects under
/// `v2/libraries/<library-id>/migrations/`, cross-checking authority and
/// compatibility against `remote_state` and `discovered_writer_ids`.
pub fn discover_and_verify_remote_baselines<P: SyncObjectProvider>(
    provider: &P,
    library_id: &LibraryId,
    runtime_mode: PublicationRuntimeMode,
    remote_state: &ReplicaState,
    discovered_writer_ids: &BTreeSet<WriterId>,
) -> RecoveryResult<RemoteBaselineDiscovery> {
    let prefix = ObjectKey::migrations_prefix(library_id);
    let raw_listed = provider.list_prefix(&prefix)?;

    // Deduplicate order-independently and fail closed on cross-library or
    // conflicting metadata entries.
    let mut dedup: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
    for entry in raw_listed {
        if entry.key.library_id() != library_id {
            return Err(RecoveryError::Format(FormatError::CrossLibraryObject {
                expected: library_id.as_str().to_string(),
                actual: entry.key.library_id().as_str().to_string(),
                object_key: entry.key.as_str(),
            }));
        }
        if !matches!(entry.key, ObjectKey::MigrationBaseline { .. }) {
            return Ok(RemoteBaselineDiscovery::Unverifiable {
                object_key: entry.key.clone(),
                reason: format!("unexpected non-baseline key under migrations/: {}", entry.key),
            });
        }
        if let Some(prev) = dedup.get(&entry.key) {
            if prev != &entry.meta {
                return Ok(RemoteBaselineDiscovery::Unverifiable {
                    object_key: entry.key.clone(),
                    reason: "conflicting duplicate metadata entries in migrations/ listing"
                        .to_string(),
                });
            }
        } else {
            dedup.insert(entry.key, entry.meta);
        }
    }

    let remote_referenced_writers = collect_referenced_writers(remote_state);

    if provider.has_unresolved_placeholders(&prefix) {
        let suspected: Vec<WriterId> = remote_referenced_writers
            .difference(discovered_writer_ids)
            .copied()
            .collect();
        return Ok(RemoteBaselineDiscovery::MissingOrDelayed {
            suspected_baseline_writers: suspected,
        });
    }
    if let Some(reason) = provider.unresolved_discovery_reason(&prefix) {
        return Ok(RemoteBaselineDiscovery::Unverifiable {
            object_key: ObjectKey::migration_baseline(
                library_id.clone(),
                Sha256Digest::from_bytes(&[]),
            ),
            reason: format!("incomplete or unresolved discovery under {prefix}: {reason}"),
        });
    }

    if dedup.is_empty() {
        let suspected: Vec<WriterId> = remote_referenced_writers
            .difference(discovered_writer_ids)
            .copied()
            .collect();
        if !suspected.is_empty() {
            return Ok(RemoteBaselineDiscovery::MissingOrDelayed {
                suspected_baseline_writers: suspected,
            });
        }
        return Ok(RemoteBaselineDiscovery::None);
    }

    let mut verified_candidates = Vec::new();
    for (key, meta) in dedup {
        let bytes = match provider.get(&key) {
            Ok(b) => b,
            Err(err) => {
                return Ok(RemoteBaselineDiscovery::Unverifiable {
                    object_key: key,
                    reason: format!("failed to fetch migration baseline: {err}"),
                });
            }
        };
        if bytes.len() as u64 != meta.byte_length {
            return Ok(RemoteBaselineDiscovery::Unverifiable {
                object_key: key,
                reason: format!(
                    "byte length mismatch: listing advertised {}, fetched {}",
                    meta.byte_length,
                    bytes.len()
                ),
            });
        }
        let actual_digest = Sha256Digest::from_bytes(&bytes);
        if actual_digest != meta.digest {
            return Ok(RemoteBaselineDiscovery::Unverifiable {
                object_key: key,
                reason: format!(
                    "digest mismatch against listing: expected {}, got {}",
                    meta.digest, actual_digest
                ),
            });
        }
        let baseline = match decode_migration_baseline(library_id, runtime_mode, &key, &bytes) {
            Ok(b) => b,
            Err(err) => {
                return Ok(RemoteBaselineDiscovery::Unverifiable {
                    object_key: key,
                    reason: err.to_string(),
                });
            }
        };
        let baseline_writer = baseline.parsed_baseline_writer_id()?;
        let baseline_state = baseline.to_replica_state()?;
        let unlisted_remote_writers: BTreeSet<WriterId> = remote_referenced_writers
            .difference(discovered_writer_ids)
            .copied()
            .collect();
        let has_other_unlisted_writer = unlisted_remote_writers
            .iter()
            .any(|w| *w != baseline_writer);
        let referenced_by_remote_writers = if has_other_unlisted_writer {
            false
        } else {
            remote_referenced_writers.contains(&baseline_writer)
                || (baseline.books.is_empty()
                    && baseline.collections.is_empty()
                    && !discovered_writer_ids.is_empty()
                    && unlisted_remote_writers.is_empty())
        };

        let mut probe_merged = remote_state.clone();
        let (compatible_with_remote_state, compatibility_error) =
            match probe_merged
                .merge_into(&baseline_state)
                .map_err(RecoveryError::Merge)
                .and_then(|_| {
                    validate_merged_state_wire_invariants(&probe_merged)
                        .map_err(RecoveryError::Format)
                }) {
                Ok(()) => (true, None),
                Err(err) => (false, Some(err.to_string())),
            };

        verified_candidates.push(VerifiedRemoteBaselineCandidate {
            object_key: key,
            baseline_id: actual_digest,
            raw_bytes: bytes,
            baseline,
            baseline_state,
            referenced_by_remote_writers,
            compatible_with_remote_state,
            compatibility_error,
        });
    }

    if verified_candidates.len() > 1 {
        // Sort deterministically by baseline_id (never relying on listing order),
        // and SKIP automatic selection.
        verified_candidates.sort_by(|a, b| a.baseline_id.cmp(&b.baseline_id));
        return Ok(RemoteBaselineDiscovery::MultipleIncompatible {
            candidates: verified_candidates,
        });
    }

    let only = verified_candidates.pop().expect("len == 1");
    if !only.compatible_with_remote_state {
        let reason = only
            .compatibility_error
            .clone()
            .unwrap_or_else(|| "baseline incompatible with remote writer state".to_string());
        return Ok(RemoteBaselineDiscovery::IncompatibleWithRemote {
            candidate: Box::new(only),
            reason,
        });
    }
    if !discovered_writer_ids.is_empty() && !only.referenced_by_remote_writers {
        return Ok(RemoteBaselineDiscovery::IncompatibleWithRemote {
            candidate: Box::new(only),
            reason: "remote baseline is not referenced by active remote writers (referenced baseline may be hidden or delayed)".to_string(),
        });
    }

    Ok(RemoteBaselineDiscovery::SingleVerified {
        candidate: Box::new(only),
    })
}

// -----------------------------------------------------------------------------
// Subsequent legacy write detection
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubsequentLegacyWrite {
    NewLegacyDevice {
        device_id_hash: String,
        event_count: u64,
        has_snapshot: bool,
    },
    SnapshotChanged {
        device_id_hash: String,
        baseline_snapshot_id: Option<String>,
        current_snapshot_id: Option<String>,
    },
    LogAdvancedOrChanged {
        device_id_hash: String,
        baseline_max_event_id: Option<String>,
        current_max_event_id: Option<String>,
        baseline_event_count: u64,
        current_event_count: u64,
    },
}

/// Compare an established `MigrationBaseline`'s `source_coverage` against a
/// fresh read-only `LegacySourceInventory` to detect any subsequent writes by
/// un-upgraded legacy clients (such as an older iPhone still writing to legacy
/// logs).
pub fn detect_subsequent_legacy_writes(
    baseline: &MigrationBaseline,
    current_legacy: &LegacySourceInventory,
) -> Vec<SubsequentLegacyWrite> {
    let mut findings = Vec::new();
    for (dev_hash, current) in &current_legacy.writer_coverage {
        let Some(prev) = baseline.source_coverage.get(dev_hash) else {
            findings.push(SubsequentLegacyWrite::NewLegacyDevice {
                device_id_hash: dev_hash.clone(),
                event_count: current.event_count,
                has_snapshot: current.snapshot_id.is_some(),
            });
            continue;
        };
        if current.snapshot_id != prev.snapshot_id
            || current.snapshot_digest != prev.snapshot_digest
        {
            findings.push(SubsequentLegacyWrite::SnapshotChanged {
                device_id_hash: dev_hash.clone(),
                baseline_snapshot_id: prev.snapshot_id.clone(),
                current_snapshot_id: current.snapshot_id.clone(),
            });
        }
        if current.max_event_id != prev.max_event_id
            || current.log_digest != prev.log_digest
            || current.event_count != prev.event_count as u64
        {
            findings.push(SubsequentLegacyWrite::LogAdvancedOrChanged {
                device_id_hash: dev_hash.clone(),
                baseline_max_event_id: prev.max_event_id.clone(),
                current_max_event_id: current.max_event_id.clone(),
                baseline_event_count: prev.event_count as u64,
                current_event_count: current.event_count,
            });
        }
    }
    findings
}

// -----------------------------------------------------------------------------
// Durable SQLite persistence (`sync_migration_baselines`, migration 018)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaselineOriginKind {
    Established,
    Joined,
    LocalCopyBack,
}

impl BaselineOriginKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Established => "established",
            Self::Joined => "joined",
            Self::LocalCopyBack => "local_copy_back",
        }
    }

    pub fn parse(raw: &str) -> RecoveryResult<Self> {
        match raw {
            "established" => Ok(Self::Established),
            "joined" => Ok(Self::Joined),
            "local_copy_back" => Ok(Self::LocalCopyBack),
            other => Err(RecoveryError::CorruptState(format!(
                "invalid sync_migration_baselines origin_kind {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMigrationBaselineRecord {
    pub library_id: String,
    pub baseline_id: Sha256Digest,
    pub baseline_object_key: Option<ObjectKey>,
    pub baseline_writer_id: WriterId,
    pub baseline_state_digest: Sha256Digest,
    pub source_coverage_digest: Sha256Digest,
    pub baseline: MigrationBaseline,
    pub origin_kind: BaselineOriginKind,
    pub applied_run_id: String,
    pub created_at: i64,
    pub updated_at: i64,
}

pub(crate) fn persist_migration_baseline_in_tx(
    tx: &Transaction<'_>,
    encoded: &EncodedMigrationBaseline,
    origin_kind: BaselineOriginKind,
    applied_run_id: &str,
    include_object_key: bool,
    now: i64,
) -> RecoveryResult<()> {
    ensure_recovery_schema_ready_on(tx)?;
    let baseline_json = std::str::from_utf8(&encoded.bytes)
        .map_err(|_| RecoveryError::Format(FormatError::InvalidUtf8))?;
    let object_key_str = include_object_key.then(|| encoded.object_key.as_str());
    tx.execute(
        "INSERT INTO sync_migration_baselines
           (library_id, baseline_id, baseline_object_key, baseline_writer_id,
            baseline_state_digest, source_coverage_digest, baseline_json,
            origin_kind, applied_run_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
         ON CONFLICT(library_id, baseline_id) DO UPDATE SET
           baseline_object_key = COALESCE(excluded.baseline_object_key, sync_migration_baselines.baseline_object_key),
           updated_at = excluded.updated_at",
        params![
            encoded.baseline.library_id,
            encoded.baseline_id.as_prefixed_str(),
            object_key_str,
            encoded.baseline.baseline_writer_id,
            encoded.baseline.baseline_state_digest,
            encoded.baseline.source_coverage_digest,
            baseline_json,
            origin_kind.as_str(),
            applied_run_id,
            now,
        ],
    )?;
    Ok(())
}

/// Load all persisted `MigrationBaseline` records from SQLite.
pub fn load_migration_baselines(db: &Db) -> RecoveryResult<Vec<StoredMigrationBaselineRecord>> {
    let conn = db.reader();
    ensure_recovery_schema_ready_on(&conn)?;
    let mut stmt = conn.prepare(
        "SELECT library_id, baseline_id, baseline_object_key, baseline_writer_id,
                baseline_state_digest, source_coverage_digest, baseline_json,
                origin_kind, applied_run_id, created_at, updated_at
         FROM sync_migration_baselines
         ORDER BY library_id ASC, baseline_id ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (
        library_id,
        baseline_id_raw,
        obj_key_raw,
        writer_raw,
        state_digest_raw,
        cov_digest_raw,
        json_raw,
        origin_raw,
        applied_run_id,
        created_at,
        updated_at,
    ) in rows
    {
        let baseline: MigrationBaseline = serde_json::from_str(&json_raw)
            .map_err(|e| RecoveryError::CorruptState(format!("stored baseline_json: {e}")))?;
        out.push(StoredMigrationBaselineRecord {
            library_id,
            baseline_id: Sha256Digest::parse_canonical(&baseline_id_raw)?,
            baseline_object_key: obj_key_raw.map(|k| ObjectKey::parse(&k)).transpose()?,
            baseline_writer_id: validate_writer_id_canonical(&writer_raw)?,
            baseline_state_digest: Sha256Digest::parse_canonical(&state_digest_raw)?,
            source_coverage_digest: Sha256Digest::parse_canonical(&cov_digest_raw)?,
            baseline,
            origin_kind: BaselineOriginKind::parse(&origin_raw)?,
            applied_run_id,
            created_at,
            updated_at,
        });
    }
    Ok(out)
}
