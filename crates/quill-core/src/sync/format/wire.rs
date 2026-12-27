//! Strict canonical wire DTOs, encoding, decoding, and full-view reconstruction
//! for `v2/libraries/<library-id>/`.
//!
//! Every struct declares its fields in strict ascending ASCII key order so
//! canonical compact UTF-8 JSON output matches Swift `JSONEncoder` with
//! `[.sortedKeys, .withoutEscapingSlashes]`. Every map validates its wire keys
//! before insertion into a `BTreeMap`, and every struct denies unknown fields.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::sync::merge::{
    AuthoringPair, BookFormat, BookRecord, BookmarkRecord, ChatMessageRecord, ChatRecord,
    CollectionMembershipRecord, CollectionRecord, ContentRef, FieldCandidate, FieldRegister,
    HighlightRecord, LifecycleState, MembershipState, ReadingPosition, ReadingStateRecord,
    ReadingStatus, ReplicaState, ReviewCounter, VersionVector, VocabMastery, VocabSchedule,
    VocabWordRecord, WriterId,
};

use super::json_strict::{deserialize_strict, parse_strict_json_object, probe_strict_header};
use super::{
    validate_entity_id, validate_generation, validate_media_type, validate_writer_id_canonical,
    verify_format_version, ChunkKind, FormatError, FormatResult, LibraryId, ObjectKey,
    ProtectionMode, Sha256Digest, FORMAT_VERSION, MAX_WIRE_INT,
};

const BOOK_COVERED_FIELDS: &[&str] = &["author", "description", "genre", "reading_state", "title"];
const HIGHLIGHT_COVERED_FIELDS: &[&str] = &["color", "note"];
const BOOKMARK_COVERED_FIELDS: &[&str] = &["label"];
const VOCAB_COVERED_FIELDS: &[&str] = &["reviews", "schedule"];
const COLLECTION_COVERED_FIELDS: &[&str] = &["name", "sort_order"];
const CHAT_COVERED_FIELDS: &[&str] = &["pinned", "title"];
const CHAT_MESSAGE_COVERED_FIELDS: &[&str] = &[];

// -----------------------------------------------------------------------------
// Public wire manifest & chunk types
// -----------------------------------------------------------------------------

/// Reference to one writer-owned immutable metadata chunk inside a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRef {
    pub object_key: ObjectKey,
    pub digest: Sha256Digest,
    pub byte_length: u64,
}

/// Reference to one shared immutable book or cover blob inside a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    pub object_key: ObjectKey,
    pub digest: Sha256Digest,
    pub byte_length: u64,
}

/// Chunk inventory of one full-view writer manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestChunks {
    pub catalog: Option<ChunkRef>,
    pub reading_state: Option<ChunkRef>,
    pub annotations: Option<ChunkRef>,
    pub chat_histories: BTreeMap<String, ChunkRef>,
    pub orphan_chat_messages: Option<ChunkRef>,
}

impl ManifestChunks {
    /// Return every referenced chunk in deterministic `(ChunkKind, optional book_id)` order.
    pub fn all_refs(&self) -> Vec<(ChunkKind, Option<&str>, &ChunkRef)> {
        let mut out = Vec::new();
        if let Some(ref c) = self.catalog {
            out.push((ChunkKind::Catalog, None, c));
        }
        if let Some(ref r) = self.reading_state {
            out.push((ChunkKind::ReadingState, None, r));
        }
        if let Some(ref a) = self.annotations {
            out.push((ChunkKind::Annotations, None, a));
        }
        for (book_id, c) in &self.chat_histories {
            out.push((ChunkKind::ChatHistory, Some(book_id.as_str()), c));
        }
        if let Some(ref o) = self.orphan_chat_messages {
            out.push((ChunkKind::OrphanChatMessages, None, o));
        }
        out
    }
}

/// Immutable full-view manifest for one `(library_id, writer_id, generation)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryManifest {
    pub format_version: u32,
    pub protection_mode: ProtectionMode,
    pub library_id: LibraryId,
    pub writer_id: WriterId,
    pub generation: u64,
    pub chunks: ManifestChunks,
    pub blobs: Vec<BlobRef>,
}

impl LibraryManifest {
    pub fn object_key(&self) -> FormatResult<ObjectKey> {
        ObjectKey::manifest(self.library_id.clone(), self.writer_id, self.generation)
    }
}

/// Decoded writer-owned catalog chunk (`books`, `collections`, `collection_memberships`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogChunk {
    pub protection_mode: ProtectionMode,
    pub library_id: LibraryId,
    pub writer_id: WriterId,
    pub books: BTreeMap<String, BookRecord>,
    pub collections: BTreeMap<String, CollectionRecord>,
    pub collection_memberships: BTreeMap<String, BTreeMap<String, CollectionMembershipRecord>>,
}

/// Decoded writer-owned reading-state chunk (`reading_states`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingStateChunk {
    pub protection_mode: ProtectionMode,
    pub library_id: LibraryId,
    pub writer_id: WriterId,
    pub reading_states: BTreeMap<String, ReadingStateRecord>,
}

/// Decoded writer-owned annotations chunk (`highlights`, `bookmarks`, `vocab_words`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationsChunk {
    pub protection_mode: ProtectionMode,
    pub library_id: LibraryId,
    pub writer_id: WriterId,
    pub highlights: BTreeMap<String, HighlightRecord>,
    pub bookmarks: BTreeMap<String, BookmarkRecord>,
    pub vocab_words: BTreeMap<String, VocabWordRecord>,
}

/// Decoded writer-owned per-book chat history chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatHistoryChunk {
    pub protection_mode: ProtectionMode,
    pub library_id: LibraryId,
    pub writer_id: WriterId,
    pub book_id: String,
    pub chats: BTreeMap<String, ChatRecord>,
    pub chat_messages: BTreeMap<String, ChatMessageRecord>,
}

/// Decoded writer-owned orphan chat messages chunk (messages whose parent chat
/// has not arrived yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanChatMessagesChunk {
    pub protection_mode: ProtectionMode,
    pub library_id: LibraryId,
    pub writer_id: WriterId,
    pub chat_messages: BTreeMap<String, ChatMessageRecord>,
}

/// One canonical encoded metadata chunk with its exact bytes and metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedChunk {
    pub kind: ChunkKind,
    pub book_id: Option<String>,
    pub chunk_ref: ChunkRef,
    pub bytes: Vec<u8>,
}

/// Complete canonical encoding of one writer generation (manifest + all
/// writer-owned chunks + required shared blob references).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedGeneration {
    pub manifest: LibraryManifest,
    pub manifest_key: ObjectKey,
    pub manifest_digest: Sha256Digest,
    pub manifest_bytes: Vec<u8>,
    pub chunks: Vec<EncodedChunk>,
}

/// Verified reconstructed writer generation and normalized `ReplicaState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructedGeneration {
    pub manifest: LibraryManifest,
    pub state: ReplicaState,
}

// -----------------------------------------------------------------------------
// Raw ordered-entry map deserialization (validates keys before map insertion)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RawEntryList<V>(Vec<(String, V)>);

impl<'de, V: Deserialize<'de>> Deserialize<'de> for RawEntryList<V> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EntryVisitor<V>(std::marker::PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for EntryVisitor<V> {
            type Value = RawEntryList<V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, V>()? {
                    entries.push((k, v));
                }
                Ok(RawEntryList(entries))
            }
        }

        deserializer.deserialize_map(EntryVisitor(std::marker::PhantomData))
    }
}

// -----------------------------------------------------------------------------
// Internal strict wire DTOs (strict alphabetical field order for canonical JSON)
// -----------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireObjectRef {
    byte_length: i64,
    digest: String,
    object_key: String,
}

#[derive(Debug, Serialize)]
struct WireManifestChunks {
    annotations: Option<WireObjectRef>,
    catalog: Option<WireObjectRef>,
    chat_histories: BTreeMap<String, WireObjectRef>,
    orphan_chat_messages: Option<WireObjectRef>,
    reading_state: Option<WireObjectRef>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWireManifestChunks {
    annotations: Option<WireObjectRef>,
    catalog: Option<WireObjectRef>,
    chat_histories: RawEntryList<WireObjectRef>,
    orphan_chat_messages: Option<WireObjectRef>,
    reading_state: Option<WireObjectRef>,
}

#[derive(Debug, Serialize)]
struct WireManifestOut {
    blobs: Vec<WireObjectRef>,
    chunks: WireManifestChunks,
    format_version: u32,
    generation: u64,
    library_id: String,
    protection_mode: &'static str,
    writer_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireManifestIn {
    blobs: Vec<WireObjectRef>,
    chunks: RawWireManifestChunks,
    format_version: i64,
    generation: i64,
    library_id: String,
    protection_mode: String,
    writer_id: String,
}

#[derive(Debug, Serialize)]
struct WireAuthoringPairOut {
    counter: u64,
    writer: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAuthoringPairIn {
    counter: i64,
    writer: String,
}

#[derive(Debug, Serialize)]
struct WireFieldCandidateOut<T> {
    author: WireAuthoringPairOut,
    supersedes: BTreeMap<String, u64>,
    value: T,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireFieldCandidateIn<T> {
    author: WireAuthoringPairIn,
    supersedes: RawEntryList<i64>,
    value: T,
}

#[derive(Debug, Serialize)]
struct WireFieldRegisterOut<T> {
    candidates: Vec<WireFieldCandidateOut<T>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireFieldRegisterIn<T> {
    candidates: Vec<WireFieldCandidateIn<T>>,
}

/// Custom-serialized lifecycle value preserving strict alphabetical key order
/// (`covered_fields` < `kind` for `Deleted`; `kind` < `suppressed_fields` for `Alive`).
#[derive(Debug)]
enum WireLifecycleOut {
    Alive {
        suppressed_fields: BTreeMap<String, BTreeMap<String, u64>>,
    },
    Deleted {
        covered_fields: BTreeMap<String, BTreeMap<String, u64>>,
    },
}

impl Serialize for WireLifecycleOut {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Alive { suppressed_fields } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("kind", "alive")?;
                map.serialize_entry("suppressed_fields", suppressed_fields)?;
                map.end()
            }
            Self::Deleted { covered_fields } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("covered_fields", covered_fields)?;
                map.serialize_entry("kind", "deleted")?;
                map.end()
            }
        }
    }
}

#[derive(Debug)]
enum WireLifecycleIn {
    Alive {
        suppressed_fields: RawEntryList<RawEntryList<i64>>,
    },
    Deleted {
        covered_fields: RawEntryList<RawEntryList<i64>>,
    },
}

impl<'de> Deserialize<'de> for WireLifecycleIn {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct LifecycleVisitor;

        impl<'de> Visitor<'de> for LifecycleVisitor {
            type Value = WireLifecycleIn;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a lifecycle state object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind: Option<String> = None;
                let mut suppressed_fields: Option<RawEntryList<RawEntryList<i64>>> = None;
                let mut covered_fields: Option<RawEntryList<RawEntryList<i64>>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "suppressed_fields" => {
                            if suppressed_fields.is_some() {
                                return Err(de::Error::duplicate_field("suppressed_fields"));
                            }
                            suppressed_fields = Some(map.next_value()?);
                        }
                        "covered_fields" => {
                            if covered_fields.is_some() {
                                return Err(de::Error::duplicate_field("covered_fields"));
                            }
                            covered_fields = Some(map.next_value()?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["kind", "suppressed_fields", "covered_fields"],
                            ));
                        }
                    }
                }

                match kind.as_deref() {
                    Some("alive") => {
                        if covered_fields.is_some() {
                            return Err(de::Error::custom(
                                "alive lifecycle state cannot contain covered_fields",
                            ));
                        }
                        let suppressed_fields = suppressed_fields
                            .ok_or_else(|| de::Error::missing_field("suppressed_fields"))?;
                        Ok(WireLifecycleIn::Alive { suppressed_fields })
                    }
                    Some("deleted") => {
                        if suppressed_fields.is_some() {
                            return Err(de::Error::custom(
                                "deleted lifecycle state cannot contain suppressed_fields",
                            ));
                        }
                        let covered_fields = covered_fields
                            .ok_or_else(|| de::Error::missing_field("covered_fields"))?;
                        Ok(WireLifecycleIn::Deleted { covered_fields })
                    }
                    Some(other) => Err(de::Error::custom(format!("unknown lifecycle kind: {other}"))),
                    None => Err(de::Error::missing_field("kind")),
                }
            }
        }

        deserializer.deserialize_map(LifecycleVisitor)
    }
}

#[derive(Debug, Serialize)]
struct WireContentRefOut {
    byte_length: u64,
    digest: String,
    media_type: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireContentRefIn {
    byte_length: i64,
    digest: String,
    media_type: String,
}

#[derive(Debug, Serialize)]
struct WireBookRecordOut {
    author: WireFieldRegisterOut<String>,
    cover_ref: Option<WireContentRefOut>,
    created_at: i64,
    description: WireFieldRegisterOut<Option<String>>,
    file_ref: WireContentRefOut,
    format: BookFormat,
    genre: WireFieldRegisterOut<Option<String>>,
    id: String,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
    title: WireFieldRegisterOut<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireBookRecordIn {
    author: WireFieldRegisterIn<String>,
    cover_ref: Option<WireContentRefIn>,
    created_at: i64,
    description: WireFieldRegisterIn<Option<String>>,
    file_ref: WireContentRefIn,
    format: BookFormat,
    genre: WireFieldRegisterIn<Option<String>>,
    id: String,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
    title: WireFieldRegisterIn<String>,
}

#[derive(Debug, Serialize)]
struct WireCollectionRecordOut {
    created_at: i64,
    id: String,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
    name: WireFieldRegisterOut<String>,
    sort_order: WireFieldRegisterOut<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCollectionRecordIn {
    created_at: i64,
    id: String,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
    name: WireFieldRegisterIn<String>,
    sort_order: WireFieldRegisterIn<i64>,
}

#[derive(Debug, Serialize)]
struct WireCollectionMembershipRecordOut {
    book_id: String,
    collection_id: String,
    state: WireFieldRegisterOut<MembershipState>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCollectionMembershipRecordIn {
    book_id: String,
    collection_id: String,
    state: WireFieldRegisterIn<MembershipState>,
}

#[derive(Debug, Serialize)]
struct WireReadingPositionOut {
    locator: Option<String>,
    progress: u8,
    status: ReadingStatus,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReadingPositionIn {
    locator: Option<String>,
    progress: i64,
    status: ReadingStatus,
}

#[derive(Debug, Serialize)]
struct WireReadingStateRecordOut {
    book_id: String,
    position: WireFieldRegisterOut<WireReadingPositionOut>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReadingStateRecordIn {
    book_id: String,
    position: WireFieldRegisterIn<WireReadingPositionIn>,
}

#[derive(Debug, Serialize)]
struct WireHighlightRecordOut {
    book_id: String,
    cfi_range: String,
    color: WireFieldRegisterOut<String>,
    created_at: Option<i64>,
    id: String,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
    note: WireFieldRegisterOut<Option<String>>,
    text_content: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireHighlightRecordIn {
    book_id: String,
    cfi_range: String,
    color: WireFieldRegisterIn<String>,
    created_at: Option<i64>,
    id: String,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
    note: WireFieldRegisterIn<Option<String>>,
    text_content: Option<String>,
}

#[derive(Debug, Serialize)]
struct WireBookmarkRecordOut {
    book_id: String,
    cfi: String,
    created_at: i64,
    id: String,
    label: WireFieldRegisterOut<Option<String>>,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireBookmarkRecordIn {
    book_id: String,
    cfi: String,
    created_at: i64,
    id: String,
    label: WireFieldRegisterIn<Option<String>>,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
}

#[derive(Debug, Serialize)]
struct WireVocabScheduleOut {
    mastery: VocabMastery,
    next_review_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireVocabScheduleIn {
    mastery: VocabMastery,
    next_review_at: Option<i64>,
}

#[derive(Debug, Serialize)]
struct WireReviewCounterOut {
    base_count: u64,
    writer_increments: BTreeMap<String, u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReviewCounterIn {
    base_count: i64,
    writer_increments: RawEntryList<i64>,
}

#[derive(Debug, Serialize)]
struct WireVocabWordRecordOut {
    book_id: String,
    cfi: Option<String>,
    context_explanation: Option<String>,
    context_sentence: Option<String>,
    created_at: i64,
    definition: String,
    id: String,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
    reviews: WireReviewCounterOut,
    schedule: WireFieldRegisterOut<WireVocabScheduleOut>,
    word: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireVocabWordRecordIn {
    book_id: String,
    cfi: Option<String>,
    context_explanation: Option<String>,
    context_sentence: Option<String>,
    created_at: i64,
    definition: String,
    id: String,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
    reviews: WireReviewCounterIn,
    schedule: WireFieldRegisterIn<WireVocabScheduleIn>,
    word: String,
}

#[derive(Debug, Serialize)]
struct WireChatRecordOut {
    book_id: String,
    created_at: i64,
    id: String,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
    metadata: Option<String>,
    model: Option<String>,
    pinned: WireFieldRegisterOut<bool>,
    title: WireFieldRegisterOut<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireChatRecordIn {
    book_id: String,
    created_at: i64,
    id: String,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
    metadata: Option<String>,
    model: Option<String>,
    pinned: WireFieldRegisterIn<bool>,
    title: WireFieldRegisterIn<String>,
}

#[derive(Debug, Serialize)]
struct WireChatMessageRecordOut {
    chat_id: String,
    content: String,
    context: Option<String>,
    created_at: i64,
    id: String,
    lifecycle: WireFieldRegisterOut<WireLifecycleOut>,
    metadata: Option<String>,
    order: u64,
    role: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireChatMessageRecordIn {
    chat_id: String,
    content: String,
    context: Option<String>,
    created_at: i64,
    id: String,
    lifecycle: WireFieldRegisterIn<WireLifecycleIn>,
    metadata: Option<String>,
    order: i64,
    role: String,
}

// Chunk envelopes (strict alphabetical field order!)

#[derive(Debug, Serialize)]
struct WireCatalogChunkOut {
    books: BTreeMap<String, WireBookRecordOut>,
    chunk_kind: &'static str,
    collection_memberships: BTreeMap<String, BTreeMap<String, WireCollectionMembershipRecordOut>>,
    collections: BTreeMap<String, WireCollectionRecordOut>,
    format_version: u32,
    library_id: String,
    protection_mode: &'static str,
    writer_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCatalogChunkIn {
    books: RawEntryList<WireBookRecordIn>,
    chunk_kind: String,
    collection_memberships: RawEntryList<RawEntryList<WireCollectionMembershipRecordIn>>,
    collections: RawEntryList<WireCollectionRecordIn>,
    format_version: i64,
    library_id: String,
    protection_mode: String,
    writer_id: String,
}

#[derive(Debug, Serialize)]
struct WireReadingStateChunkOut {
    chunk_kind: &'static str,
    format_version: u32,
    library_id: String,
    protection_mode: &'static str,
    reading_states: BTreeMap<String, WireReadingStateRecordOut>,
    writer_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReadingStateChunkIn {
    chunk_kind: String,
    format_version: i64,
    library_id: String,
    protection_mode: String,
    reading_states: RawEntryList<WireReadingStateRecordIn>,
    writer_id: String,
}

#[derive(Debug, Serialize)]
struct WireAnnotationsChunkOut {
    bookmarks: BTreeMap<String, WireBookmarkRecordOut>,
    chunk_kind: &'static str,
    format_version: u32,
    highlights: BTreeMap<String, WireHighlightRecordOut>,
    library_id: String,
    protection_mode: &'static str,
    vocab_words: BTreeMap<String, WireVocabWordRecordOut>,
    writer_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAnnotationsChunkIn {
    bookmarks: RawEntryList<WireBookmarkRecordIn>,
    chunk_kind: String,
    format_version: i64,
    highlights: RawEntryList<WireHighlightRecordIn>,
    library_id: String,
    protection_mode: String,
    vocab_words: RawEntryList<WireVocabWordRecordIn>,
    writer_id: String,
}

#[derive(Debug, Serialize)]
struct WireChatHistoryChunkOut {
    book_id: String,
    chat_messages: BTreeMap<String, WireChatMessageRecordOut>,
    chats: BTreeMap<String, WireChatRecordOut>,
    chunk_kind: &'static str,
    format_version: u32,
    library_id: String,
    protection_mode: &'static str,
    writer_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireChatHistoryChunkIn {
    book_id: String,
    chat_messages: RawEntryList<WireChatMessageRecordIn>,
    chats: RawEntryList<WireChatRecordIn>,
    chunk_kind: String,
    format_version: i64,
    library_id: String,
    protection_mode: String,
    writer_id: String,
}

#[derive(Debug, Serialize)]
struct WireOrphanChatMessagesChunkOut {
    chat_messages: BTreeMap<String, WireChatMessageRecordOut>,
    chunk_kind: &'static str,
    format_version: u32,
    library_id: String,
    protection_mode: &'static str,
    writer_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireOrphanChatMessagesChunkIn {
    chat_messages: RawEntryList<WireChatMessageRecordIn>,
    chunk_kind: String,
    format_version: i64,
    library_id: String,
    protection_mode: String,
    writer_id: String,
}

// -----------------------------------------------------------------------------
// Numeric & envelope validation helpers
// -----------------------------------------------------------------------------

fn check_positive_u64(field: &'static str, value: u64) -> FormatResult<u64> {
    if value == 0 {
        return Err(FormatError::NonPositiveValue { field });
    }
    if value > MAX_WIRE_INT {
        return Err(FormatError::IntegerOutOfBounds {
            field,
            detail: format!("{value} exceeds MAX_WIRE_INT ({MAX_WIRE_INT})"),
        });
    }
    Ok(value)
}

fn check_non_negative_u64(field: &'static str, value: u64) -> FormatResult<u64> {
    if value > MAX_WIRE_INT {
        return Err(FormatError::IntegerOutOfBounds {
            field,
            detail: format!("{value} exceeds MAX_WIRE_INT ({MAX_WIRE_INT})"),
        });
    }
    Ok(value)
}

fn parse_positive_i64(field: &'static str, value: i64) -> FormatResult<u64> {
    if value <= 0 {
        return Err(FormatError::NonPositiveValue { field });
    }
    Ok(value as u64)
}

fn parse_non_negative_i64(field: &'static str, value: i64) -> FormatResult<u64> {
    if value < 0 {
        return Err(FormatError::IntegerOutOfBounds {
            field,
            detail: format!("{value} must be >= 0"),
        });
    }
    Ok(value as u64)
}

fn parse_strict_typed<T>(bytes: &[u8]) -> FormatResult<T>
where
    T: serde::de::DeserializeOwned,
{
    let root = parse_strict_json_object(bytes)?;
    probe_strict_header(&root)?;
    deserialize_strict(root)
}

fn verify_chunk_ref_key(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_kind: ChunkKind,
    expected_ref: &ChunkRef,
) -> FormatResult<()> {
    let _ = check_positive_u64("chunk.byte_length", expected_ref.byte_length)?;
    if expected_ref.byte_length > super::MAX_METADATA_OBJECT_BYTES as u64 {
        return Err(FormatError::MetadataObjectTooLarge {
            actual: expected_ref.byte_length as usize,
            max: super::MAX_METADATA_OBJECT_BYTES,
        });
    }
    let expected_key = ObjectKey::chunk(
        expected_library.clone(),
        expected_writer,
        expected_kind,
        expected_ref.digest.clone(),
    );
    if expected_ref.object_key != expected_key {
        if expected_ref.object_key.library_id() != expected_library {
            return Err(FormatError::CrossLibraryObject {
                expected: expected_library.as_str().to_string(),
                actual: expected_ref.object_key.library_id().as_str().to_string(),
                object_key: expected_ref.object_key.as_str(),
            });
        }
        if let ObjectKey::Chunk { writer_id, .. } = &expected_ref.object_key {
            if *writer_id != expected_writer {
                return Err(FormatError::CrossWriterObject {
                    expected: expected_writer,
                    actual: *writer_id,
                    object_key: expected_ref.object_key.as_str(),
                });
            }
        }
        return Err(FormatError::MisplacedObject {
            expected_key: expected_key.as_str(),
            actual_key: expected_ref.object_key.as_str(),
        });
    }
    Ok(())
}

/// Reject raw SQLite database, WAL, or rollback-journal headers in book/cover
/// blob bytes before staging or after retrieval.
pub fn check_blob_payload_allowed(object_key: &ObjectKey, bytes: &[u8]) -> FormatResult<()> {
    const SQLITE_DB_MAGIC: &[u8; 16] = b"SQLite format 3\0";
    const SQLITE_WAL_MAGIC_LE: [u8; 4] = [0x37, 0x7f, 0x06, 0x82];
    const SQLITE_WAL_MAGIC_BE: [u8; 4] = [0x37, 0x7f, 0x06, 0x83];
    const SQLITE_WAL_FORMAT_V3007000: [u8; 4] = [0x00, 0x2d, 0xe2, 0x18];
    const SQLITE_JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

    if bytes.starts_with(SQLITE_DB_MAGIC) {
        return Err(FormatError::ForbiddenDatabaseBlob {
            object_key: object_key.as_str(),
            kind: "SQLite database",
        });
    }
    if bytes.len() >= 8
        && (bytes[0..4] == SQLITE_WAL_MAGIC_LE || bytes[0..4] == SQLITE_WAL_MAGIC_BE)
        && bytes[4..8] == SQLITE_WAL_FORMAT_V3007000
    {
        return Err(FormatError::ForbiddenDatabaseBlob {
            object_key: object_key.as_str(),
            kind: "SQLite WAL",
        });
    }
    if bytes.starts_with(&SQLITE_JOURNAL_MAGIC) {
        return Err(FormatError::ForbiddenDatabaseBlob {
            object_key: object_key.as_str(),
            kind: "SQLite rollback journal",
        });
    }
    Ok(())
}

/// Validate aggregate cross-writer wire invariants on a merged `ReplicaState`:
/// consistent byte lengths per shared digest across all books, and checked
/// vocabulary review totals within `MAX_WIRE_INT` (`i64::MAX`).
pub fn validate_merged_state_wire_invariants(state: &ReplicaState) -> FormatResult<()> {
    let _ = collect_all_book_blob_lengths(&state.books)?;
    for (vocab_id, record) in &state.vocab_words {
        let total = record.reviews.total_checked(vocab_id)?;
        check_non_negative_u64("reviews.total", total)?;
    }
    Ok(())
}

fn verify_raw_bytes(
    object_key: &ObjectKey,
    expected_length: u64,
    expected_digest: &Sha256Digest,
    bytes: &[u8],
) -> FormatResult<()> {
    let actual_length = bytes.len() as u64;
    if actual_length != expected_length {
        return Err(FormatError::ByteLengthMismatch {
            object_key: object_key.as_str(),
            expected: expected_length,
            actual: actual_length,
        });
    }
    let actual_digest = Sha256Digest::from_bytes(bytes);
    if actual_digest != *expected_digest {
        return Err(FormatError::DigestMismatch {
            object_key: object_key.as_str(),
            expected: expected_digest.as_prefixed_str(),
            actual: actual_digest.as_prefixed_str(),
        });
    }
    Ok(())
}

struct ChunkEnvelopeHeader<'a> {
    format_version: i64,
    protection_mode: &'a str,
    library_id: &'a str,
    writer_id: &'a str,
    chunk_kind: &'a str,
}

fn check_envelope_identity(
    object_key: &ObjectKey,
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_kind: ChunkKind,
    header: ChunkEnvelopeHeader<'_>,
) -> FormatResult<ProtectionMode> {
    let _ = verify_format_version(header.format_version)?;
    let protection_mode = ProtectionMode::parse(header.protection_mode)?;
    let actual_library = LibraryId::parse(header.library_id)?;
    if actual_library != *expected_library {
        return Err(FormatError::CrossLibraryObject {
            expected: expected_library.as_str().to_string(),
            actual: actual_library.as_str().to_string(),
            object_key: object_key.as_str(),
        });
    }
    let actual_writer = validate_writer_id_canonical(header.writer_id)?;
    if actual_writer != expected_writer {
        return Err(FormatError::CrossWriterObject {
            expected: expected_writer,
            actual: actual_writer,
            object_key: object_key.as_str(),
        });
    }
    let actual_kind = ChunkKind::parse_wire_name(header.chunk_kind).ok_or_else(|| {
        FormatError::MalformedJson {
            detail: format!("unknown chunk_kind {:?}", header.chunk_kind),
        }
    })?;
    if actual_kind != expected_kind {
        return Err(FormatError::ChunkKindMismatch {
            expected: expected_kind,
            actual: actual_kind,
            object_key: object_key.as_str(),
        });
    }
    Ok(protection_mode)
}

// -----------------------------------------------------------------------------
// Encode conversion helpers (ReplicaState -> canonical wire DTOs)
// -----------------------------------------------------------------------------

fn encode_version_vector(vv: &VersionVector) -> FormatResult<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    for (&writer, &counter) in vv.entries() {
        let counter = check_positive_u64("supersedes", counter)?;
        out.insert(writer.to_string(), counter);
    }
    Ok(out)
}

fn encode_register<T, U, F>(
    register: &FieldRegister<T>,
    mut convert: F,
) -> FormatResult<WireFieldRegisterOut<U>>
where
    F: FnMut(&T) -> FormatResult<U>,
{
    let mut candidates = Vec::with_capacity(register.candidates.len());
    for candidate in &register.candidates {
        let counter = check_positive_u64("counter", candidate.author.counter)?;
        let supersedes = encode_version_vector(&candidate.supersedes)?;
        candidates.push(WireFieldCandidateOut {
            author: WireAuthoringPairOut {
                counter,
                writer: candidate.author.writer.to_string(),
            },
            supersedes,
            value: convert(&candidate.value)?,
        });
    }
    Ok(WireFieldRegisterOut { candidates })
}

fn encode_covered_fields(
    kind: &'static str,
    allowed_fields: &[&str],
    fields: &BTreeMap<String, VersionVector>,
) -> FormatResult<BTreeMap<String, BTreeMap<String, u64>>> {
    let mut out = BTreeMap::new();
    for (field, vv) in fields {
        if !allowed_fields.contains(&field.as_str()) {
            return Err(FormatError::InvalidFieldName {
                kind,
                field: field.clone(),
            });
        }
        let encoded_vv = encode_version_vector(vv)?;
        if !encoded_vv.is_empty() {
            out.insert(field.clone(), encoded_vv);
        }
    }
    Ok(out)
}

fn encode_lifecycle(
    kind: &'static str,
    allowed_fields: &[&str],
    register: &FieldRegister<LifecycleState>,
) -> FormatResult<WireFieldRegisterOut<WireLifecycleOut>> {
    encode_register(register, |state| match state {
        LifecycleState::Alive { suppressed_fields } => Ok(WireLifecycleOut::Alive {
            suppressed_fields: encode_covered_fields(kind, allowed_fields, suppressed_fields)?,
        }),
        LifecycleState::Deleted { covered_fields } => Ok(WireLifecycleOut::Deleted {
            covered_fields: encode_covered_fields(kind, allowed_fields, covered_fields)?,
        }),
    })
}

fn encode_content_ref(content_ref: &ContentRef) -> FormatResult<WireContentRefOut> {
    let digest = Sha256Digest::parse_canonical(&content_ref.digest)?;
    let byte_length = check_positive_u64("byte_length", content_ref.byte_length)?;
    validate_media_type(&content_ref.media_type)?;
    Ok(WireContentRefOut {
        byte_length,
        digest: digest.as_prefixed_str(),
        media_type: content_ref.media_type.clone(),
    })
}

fn encode_book(book: &BookRecord) -> FormatResult<WireBookRecordOut> {
    validate_entity_id("book", &book.id)?;
    Ok(WireBookRecordOut {
        author: encode_register(&book.author, |v| Ok(v.clone()))?,
        cover_ref: book.cover_ref.as_ref().map(encode_content_ref).transpose()?,
        created_at: book.created_at,
        description: encode_register(&book.description, |v| Ok(v.clone()))?,
        file_ref: encode_content_ref(&book.file_ref)?,
        format: book.format,
        genre: encode_register(&book.genre, |v| Ok(v.clone()))?,
        id: book.id.clone(),
        lifecycle: encode_lifecycle("book", BOOK_COVERED_FIELDS, &book.lifecycle)?,
        title: encode_register(&book.title, |v| Ok(v.clone()))?,
    })
}

fn encode_collection(col: &CollectionRecord) -> FormatResult<WireCollectionRecordOut> {
    validate_entity_id("collection", &col.id)?;
    Ok(WireCollectionRecordOut {
        created_at: col.created_at,
        id: col.id.clone(),
        lifecycle: encode_lifecycle("collection", COLLECTION_COVERED_FIELDS, &col.lifecycle)?,
        name: encode_register(&col.name, |v| Ok(v.clone()))?,
        sort_order: encode_register(&col.sort_order, |v| Ok(*v))?,
    })
}

fn encode_membership(
    rec: &CollectionMembershipRecord,
) -> FormatResult<WireCollectionMembershipRecordOut> {
    validate_entity_id("collection", &rec.collection_id)?;
    validate_entity_id("book", &rec.book_id)?;
    Ok(WireCollectionMembershipRecordOut {
        book_id: rec.book_id.clone(),
        collection_id: rec.collection_id.clone(),
        state: encode_register(&rec.state, |v| Ok(*v))?,
    })
}

fn encode_reading_state(rec: &ReadingStateRecord) -> FormatResult<WireReadingStateRecordOut> {
    validate_entity_id("book", &rec.book_id)?;
    Ok(WireReadingStateRecordOut {
        book_id: rec.book_id.clone(),
        position: encode_register(&rec.position, |pos| {
            pos.validate()?;
            Ok(WireReadingPositionOut {
                locator: pos.locator.clone(),
                progress: pos.progress,
                status: pos.status,
            })
        })?,
    })
}

fn encode_highlight(rec: &HighlightRecord) -> FormatResult<WireHighlightRecordOut> {
    validate_entity_id("highlight", &rec.id)?;
    validate_entity_id("book", &rec.book_id)?;
    Ok(WireHighlightRecordOut {
        book_id: rec.book_id.clone(),
        cfi_range: rec.cfi_range.clone(),
        color: encode_register(&rec.color, |v| Ok(v.clone()))?,
        created_at: rec.created_at,
        id: rec.id.clone(),
        lifecycle: encode_lifecycle("highlight", HIGHLIGHT_COVERED_FIELDS, &rec.lifecycle)?,
        note: encode_register(&rec.note, |v| Ok(v.clone()))?,
        text_content: rec.text_content.clone(),
    })
}

fn encode_bookmark(rec: &BookmarkRecord) -> FormatResult<WireBookmarkRecordOut> {
    validate_entity_id("bookmark", &rec.id)?;
    validate_entity_id("book", &rec.book_id)?;
    Ok(WireBookmarkRecordOut {
        book_id: rec.book_id.clone(),
        cfi: rec.cfi.clone(),
        created_at: rec.created_at,
        id: rec.id.clone(),
        label: encode_register(&rec.label, |v| Ok(v.clone()))?,
        lifecycle: encode_lifecycle("bookmark", BOOKMARK_COVERED_FIELDS, &rec.lifecycle)?,
    })
}

fn encode_vocab(rec: &VocabWordRecord) -> FormatResult<WireVocabWordRecordOut> {
    validate_entity_id("vocab_word", &rec.id)?;
    validate_entity_id("book", &rec.book_id)?;
    let base_count = check_non_negative_u64("reviews.base_count", rec.reviews.base_count)?;
    let total = rec.reviews.total_checked(&rec.id)?;
    check_non_negative_u64("reviews.total", total)?;
    let mut writer_increments = BTreeMap::new();
    for (&writer, &count) in &rec.reviews.writer_increments {
        let count = check_positive_u64("reviews.writer_increments", count)?;
        writer_increments.insert(writer.to_string(), count);
    }
    Ok(WireVocabWordRecordOut {
        book_id: rec.book_id.clone(),
        cfi: rec.cfi.clone(),
        context_explanation: rec.context_explanation.clone(),
        context_sentence: rec.context_sentence.clone(),
        created_at: rec.created_at,
        definition: rec.definition.clone(),
        id: rec.id.clone(),
        lifecycle: encode_lifecycle("vocab_word", VOCAB_COVERED_FIELDS, &rec.lifecycle)?,
        reviews: WireReviewCounterOut {
            base_count,
            writer_increments,
        },
        schedule: encode_register(&rec.schedule, |s| {
            Ok(WireVocabScheduleOut {
                mastery: s.mastery,
                next_review_at: s.next_review_at,
            })
        })?,
        word: rec.word.clone(),
    })
}

fn encode_chat(rec: &ChatRecord) -> FormatResult<WireChatRecordOut> {
    validate_entity_id("chat", &rec.id)?;
    validate_entity_id("book", &rec.book_id)?;
    Ok(WireChatRecordOut {
        book_id: rec.book_id.clone(),
        created_at: rec.created_at,
        id: rec.id.clone(),
        lifecycle: encode_lifecycle("chat", CHAT_COVERED_FIELDS, &rec.lifecycle)?,
        metadata: rec.metadata.clone(),
        model: rec.model.clone(),
        pinned: encode_register(&rec.pinned, |v| Ok(*v))?,
        title: encode_register(&rec.title, |v| Ok(v.clone()))?,
    })
}

fn encode_chat_message(rec: &ChatMessageRecord) -> FormatResult<WireChatMessageRecordOut> {
    validate_entity_id("chat_message", &rec.id)?;
    validate_entity_id("chat", &rec.chat_id)?;
    rec.validate()?;
    let order = check_positive_u64("chat_message.order", rec.order)?;
    Ok(WireChatMessageRecordOut {
        chat_id: rec.chat_id.clone(),
        content: rec.content.clone(),
        context: rec.context.clone(),
        created_at: rec.created_at,
        id: rec.id.clone(),
        lifecycle: encode_lifecycle("chat_message", CHAT_MESSAGE_COVERED_FIELDS, &rec.lifecycle)?,
        metadata: rec.metadata.clone(),
        order,
        role: rec.role.clone(),
    })
}

fn to_canonical_json_bytes<T: Serialize>(value: &T) -> FormatResult<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(|e| FormatError::MalformedJson {
        detail: e.to_string(),
    })?;
    if bytes.len() > super::MAX_METADATA_OBJECT_BYTES {
        return Err(FormatError::MetadataObjectTooLarge {
            actual: bytes.len(),
            max: super::MAX_METADATA_OBJECT_BYTES,
        });
    }
    Ok(bytes)
}

fn collect_all_book_blob_lengths(
    books: &BTreeMap<String, BookRecord>,
) -> FormatResult<BTreeMap<Sha256Digest, u64>> {
    let mut lengths: BTreeMap<Sha256Digest, u64> = BTreeMap::new();
    for book in books.values() {
        for content_ref in std::iter::once(&book.file_ref).chain(book.cover_ref.iter()) {
            let digest = Sha256Digest::parse_canonical(&content_ref.digest)?;
            let byte_length = check_positive_u64("byte_length", content_ref.byte_length)?;
            if let Some(&existing) = lengths.get(&digest) {
                if existing != byte_length {
                    return Err(FormatError::ConflictingBlobLength {
                        digest: digest.as_prefixed_str(),
                        first: existing,
                        second: byte_length,
                    });
                }
            } else {
                lengths.insert(digest, byte_length);
            }
        }
    }
    Ok(lengths)
}

fn required_live_blobs(
    library_id: &LibraryId,
    state: &ReplicaState,
) -> FormatResult<Vec<BlobRef>> {
    let _ = collect_all_book_blob_lengths(&state.books)?;
    let projection = state.project();
    let mut by_digest: BTreeMap<Sha256Digest, u64> = BTreeMap::new();
    for content_ref in &projection.content_refs {
        let digest = Sha256Digest::parse_canonical(&content_ref.digest)?;
        let byte_length = check_positive_u64("byte_length", content_ref.byte_length)?;
        if let Some(&existing) = by_digest.get(&digest) {
            if existing != byte_length {
                return Err(FormatError::ConflictingBlobLength {
                    digest: digest.as_prefixed_str(),
                    first: existing,
                    second: byte_length,
                });
            }
        } else {
            by_digest.insert(digest, byte_length);
        }
    }

    Ok(by_digest
        .into_iter()
        .map(|(digest, byte_length)| BlobRef {
            object_key: ObjectKey::blob(library_id.clone(), digest.clone()),
            digest,
            byte_length,
        })
        .collect())
}

fn make_encoded_chunk(
    library_id: &LibraryId,
    writer_id: WriterId,
    kind: ChunkKind,
    book_id: Option<String>,
    bytes: Vec<u8>,
) -> FormatResult<EncodedChunk> {
    let byte_length = check_positive_u64("chunk.byte_length", bytes.len() as u64)?;
    let digest = Sha256Digest::from_bytes(&bytes);
    let object_key = ObjectKey::chunk(library_id.clone(), writer_id, kind, digest.clone());
    Ok(EncodedChunk {
        kind,
        book_id,
        chunk_ref: ChunkRef {
            object_key,
            digest,
            byte_length,
        },
        bytes,
    })
}

fn wire_object_ref_from_chunk(chunk_ref: &ChunkRef) -> WireObjectRef {
    WireObjectRef {
        byte_length: chunk_ref.byte_length as i64,
        digest: chunk_ref.digest.as_prefixed_str(),
        object_key: chunk_ref.object_key.as_str(),
    }
}

fn wire_object_ref_from_blob(blob_ref: &BlobRef) -> WireObjectRef {
    WireObjectRef {
        byte_length: blob_ref.byte_length as i64,
        digest: blob_ref.digest.as_prefixed_str(),
        object_key: blob_ref.object_key.as_str(),
    }
}

/// Encode a full `ReplicaState` into canonical immutable v2 chunks and a
/// full-view manifest for `(library_id, writer_id, generation)` under
/// `ProtectionMode::UnencryptedTestDraft` (offline simulator draft fixtures).
pub fn encode_writer_generation(
    library_id: &LibraryId,
    writer_id: WriterId,
    generation: u64,
    state: &ReplicaState,
) -> FormatResult<EncodedGeneration> {
    encode_writer_generation_with_mode(
        library_id,
        writer_id,
        generation,
        state,
        ProtectionMode::UnencryptedTestDraft,
    )
}

/// Encode a full `ReplicaState` into canonical immutable v2 chunks and a
/// full-view manifest for `(library_id, writer_id, generation)` using the
/// explicit `protection_mode` across the manifest and every emitted chunk.
///
/// The input `ReplicaState` is normalized on a clone and never mutated. Empty
/// domains are omitted from the manifest; deleted books keep their tombstone
/// history in `catalog` while omitting unreferenced blobs from `manifest.blobs`.
pub fn encode_writer_generation_with_mode(
    library_id: &LibraryId,
    writer_id: WriterId,
    generation: u64,
    state: &ReplicaState,
    protection_mode: ProtectionMode,
) -> FormatResult<EncodedGeneration> {
    let generation = validate_generation(generation)?;
    let mut normalized = state.clone();
    normalized.normalize()?;

    let mut chunks_out: Vec<EncodedChunk> = Vec::new();
    let mut manifest_chunks = ManifestChunks::default();

    // 1. Catalog chunk: books, collections, collection_memberships
    if !normalized.books.is_empty()
        || !normalized.collections.is_empty()
        || !normalized.collection_memberships.is_empty()
    {
        let mut books = BTreeMap::new();
        for (book_id, record) in &normalized.books {
            validate_entity_id("book", book_id)?;
            books.insert(book_id.clone(), encode_book(record)?);
        }
        let mut collections = BTreeMap::new();
        for (col_id, record) in &normalized.collections {
            validate_entity_id("collection", col_id)?;
            collections.insert(col_id.clone(), encode_collection(record)?);
        }
        let mut collection_memberships = BTreeMap::new();
        for (col_id, members) in &normalized.collection_memberships {
            validate_entity_id("collection", col_id)?;
            if members.is_empty() {
                continue;
            }
            let mut inner = BTreeMap::new();
            for (book_id, record) in members {
                validate_entity_id("book", book_id)?;
                inner.insert(book_id.clone(), encode_membership(record)?);
            }
            collection_memberships.insert(col_id.clone(), inner);
        }
        let payload = WireCatalogChunkOut {
            books,
            chunk_kind: ChunkKind::Catalog.wire_name(),
            collection_memberships,
            collections,
            format_version: FORMAT_VERSION,
            library_id: library_id.as_str().to_string(),
            protection_mode: protection_mode.as_str(),
            writer_id: writer_id.to_string(),
        };
        let encoded = make_encoded_chunk(
            library_id,
            writer_id,
            ChunkKind::Catalog,
            None,
            to_canonical_json_bytes(&payload)?,
        )?;
        manifest_chunks.catalog = Some(encoded.chunk_ref.clone());
        chunks_out.push(encoded);
    }

    // 2. Reading state chunk
    if !normalized.reading_states.is_empty() {
        let mut reading_states = BTreeMap::new();
        for (book_id, record) in &normalized.reading_states {
            validate_entity_id("book", book_id)?;
            reading_states.insert(book_id.clone(), encode_reading_state(record)?);
        }
        let payload = WireReadingStateChunkOut {
            chunk_kind: ChunkKind::ReadingState.wire_name(),
            format_version: FORMAT_VERSION,
            library_id: library_id.as_str().to_string(),
            protection_mode: protection_mode.as_str(),
            reading_states,
            writer_id: writer_id.to_string(),
        };
        let encoded = make_encoded_chunk(
            library_id,
            writer_id,
            ChunkKind::ReadingState,
            None,
            to_canonical_json_bytes(&payload)?,
        )?;
        manifest_chunks.reading_state = Some(encoded.chunk_ref.clone());
        chunks_out.push(encoded);
    }

    // 3. Annotations chunk: highlights, bookmarks, vocab_words
    if !normalized.highlights.is_empty()
        || !normalized.bookmarks.is_empty()
        || !normalized.vocab_words.is_empty()
    {
        let mut highlights = BTreeMap::new();
        for (id, record) in &normalized.highlights {
            validate_entity_id("highlight", id)?;
            highlights.insert(id.clone(), encode_highlight(record)?);
        }
        let mut bookmarks = BTreeMap::new();
        for (id, record) in &normalized.bookmarks {
            validate_entity_id("bookmark", id)?;
            bookmarks.insert(id.clone(), encode_bookmark(record)?);
        }
        let mut vocab_words = BTreeMap::new();
        for (id, record) in &normalized.vocab_words {
            validate_entity_id("vocab_word", id)?;
            vocab_words.insert(id.clone(), encode_vocab(record)?);
        }
        let payload = WireAnnotationsChunkOut {
            bookmarks,
            chunk_kind: ChunkKind::Annotations.wire_name(),
            format_version: FORMAT_VERSION,
            highlights,
            library_id: library_id.as_str().to_string(),
            protection_mode: protection_mode.as_str(),
            vocab_words,
            writer_id: writer_id.to_string(),
        };
        let encoded = make_encoded_chunk(
            library_id,
            writer_id,
            ChunkKind::Annotations,
            None,
            to_canonical_json_bytes(&payload)?,
        )?;
        manifest_chunks.annotations = Some(encoded.chunk_ref.clone());
        chunks_out.push(encoded);
    }

    // 4. Per-book chat history chunks + orphan chat messages chunk
    let mut chats_by_book: BTreeMap<String, BTreeMap<String, WireChatRecordOut>> = BTreeMap::new();
    let mut chat_to_book: BTreeMap<String, String> = BTreeMap::new();
    for (chat_id, chat) in &normalized.chats {
        validate_entity_id("chat", chat_id)?;
        validate_entity_id("book", &chat.book_id)?;
        chat_to_book.insert(chat_id.clone(), chat.book_id.clone());
        chats_by_book
            .entry(chat.book_id.clone())
            .or_default()
            .insert(chat_id.clone(), encode_chat(chat)?);
    }

    let mut msgs_by_book: BTreeMap<String, BTreeMap<String, WireChatMessageRecordOut>> =
        BTreeMap::new();
    let mut orphan_messages: BTreeMap<String, WireChatMessageRecordOut> = BTreeMap::new();
    for (msg_id, msg) in &normalized.chat_messages {
        validate_entity_id("chat_message", msg_id)?;
        let encoded_msg = encode_chat_message(msg)?;
        if let Some(book_id) = chat_to_book.get(&msg.chat_id) {
            msgs_by_book
                .entry(book_id.clone())
                .or_default()
                .insert(msg_id.clone(), encoded_msg);
        } else {
            orphan_messages.insert(msg_id.clone(), encoded_msg);
        }
    }

    for (book_id, chats) in chats_by_book {
        let chat_messages = msgs_by_book.remove(&book_id).unwrap_or_default();
        let payload = WireChatHistoryChunkOut {
            book_id: book_id.clone(),
            chat_messages,
            chats,
            chunk_kind: ChunkKind::ChatHistory.wire_name(),
            format_version: FORMAT_VERSION,
            library_id: library_id.as_str().to_string(),
            protection_mode: protection_mode.as_str(),
            writer_id: writer_id.to_string(),
        };
        let encoded = make_encoded_chunk(
            library_id,
            writer_id,
            ChunkKind::ChatHistory,
            Some(book_id.clone()),
            to_canonical_json_bytes(&payload)?,
        )?;
        manifest_chunks
            .chat_histories
            .insert(book_id, encoded.chunk_ref.clone());
        chunks_out.push(encoded);
    }

    if !orphan_messages.is_empty() {
        let payload = WireOrphanChatMessagesChunkOut {
            chat_messages: orphan_messages,
            chunk_kind: ChunkKind::OrphanChatMessages.wire_name(),
            format_version: FORMAT_VERSION,
            library_id: library_id.as_str().to_string(),
            protection_mode: protection_mode.as_str(),
            writer_id: writer_id.to_string(),
        };
        let encoded = make_encoded_chunk(
            library_id,
            writer_id,
            ChunkKind::OrphanChatMessages,
            None,
            to_canonical_json_bytes(&payload)?,
        )?;
        manifest_chunks.orphan_chat_messages = Some(encoded.chunk_ref.clone());
        chunks_out.push(encoded);
    }

    // 5. Required shared blobs for currently alive books (deleted books keep
    // their tombstone history in catalog without requiring gone/un-uploaded blobs)
    let blobs = required_live_blobs(library_id, &normalized)?;

    let wire_manifest = WireManifestOut {
        blobs: blobs.iter().map(wire_object_ref_from_blob).collect(),
        chunks: WireManifestChunks {
            annotations: manifest_chunks
                .annotations
                .as_ref()
                .map(wire_object_ref_from_chunk),
            catalog: manifest_chunks
                .catalog
                .as_ref()
                .map(wire_object_ref_from_chunk),
            chat_histories: manifest_chunks
                .chat_histories
                .iter()
                .map(|(k, v)| (k.clone(), wire_object_ref_from_chunk(v)))
                .collect(),
            orphan_chat_messages: manifest_chunks
                .orphan_chat_messages
                .as_ref()
                .map(wire_object_ref_from_chunk),
            reading_state: manifest_chunks
                .reading_state
                .as_ref()
                .map(wire_object_ref_from_chunk),
        },
        format_version: FORMAT_VERSION,
        generation,
        library_id: library_id.as_str().to_string(),
        protection_mode: protection_mode.as_str(),
        writer_id: writer_id.to_string(),
    };

    let manifest = LibraryManifest {
        format_version: FORMAT_VERSION,
        protection_mode,
        library_id: library_id.clone(),
        writer_id,
        generation,
        chunks: manifest_chunks,
        blobs,
    };
    let manifest_key = manifest.object_key()?;
    let manifest_bytes = to_canonical_json_bytes(&wire_manifest)?;
    let manifest_digest = Sha256Digest::from_bytes(&manifest_bytes);

    Ok(EncodedGeneration {
        manifest,
        manifest_key,
        manifest_digest,
        manifest_bytes,
        chunks: chunks_out,
    })
}

// -----------------------------------------------------------------------------
// Decode conversion helpers (strict validation BEFORE map insertion!)
// -----------------------------------------------------------------------------

fn decode_version_vector(
    field: &'static str,
    raw: RawEntryList<i64>,
) -> FormatResult<VersionVector> {
    let mut entries = BTreeMap::new();
    for (writer_str, counter_i64) in raw.0 {
        let writer = validate_writer_id_canonical(&writer_str)?;
        let counter = parse_positive_i64(field, counter_i64)?;
        if entries.insert(writer, counter).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: writer_str,
                path: field.to_string(),
            });
        }
    }
    Ok(VersionVector::from_entries(entries))
}

fn decode_register<In, Out, F>(
    entity_id: &str,
    field: &'static str,
    raw: WireFieldRegisterIn<In>,
    mut convert: F,
) -> FormatResult<FieldRegister<Out>>
where
    Out: Clone + Eq,
    F: FnMut(In) -> FormatResult<Out>,
{
    let mut decoded: Vec<FieldCandidate<Out>> = Vec::with_capacity(raw.candidates.len());
    let mut prev_author: Option<AuthoringPair> = None;

    for raw_candidate in raw.candidates {
        let writer = validate_writer_id_canonical(&raw_candidate.author.writer)?;
        let counter = parse_positive_i64("counter", raw_candidate.author.counter)?;
        let author = AuthoringPair::new(writer, counter)?;
        if let Some(prev) = prev_author {
            if author == prev {
                return Err(FormatError::DuplicateAuthoringPair {
                    entity_id: entity_id.to_string(),
                    field,
                    author,
                });
            }
            if author > prev {
                return Err(FormatError::UnsortedCandidates {
                    entity_id: entity_id.to_string(),
                    field,
                });
            }
        }
        prev_author = Some(author);
        let supersedes = decode_version_vector("supersedes", raw_candidate.supersedes)?;
        let value = convert(raw_candidate.value)?;
        let candidate = FieldCandidate::new(value, author, supersedes)?;
        decoded.push(candidate);
    }

    for (idx, candidate) in decoded.iter().enumerate() {
        for (other_idx, other) in decoded.iter().enumerate() {
            if other_idx != idx && other.supersedes_candidate(candidate) {
                return Err(FormatError::SupersededWireCandidate {
                    entity_id: entity_id.to_string(),
                    field,
                    author: candidate.author,
                });
            }
        }
    }

    Ok(FieldRegister::from_candidates(decoded)?)
}

fn decode_covered_fields(
    kind: &'static str,
    entity_id: &str,
    allowed_fields: &[&str],
    raw: RawEntryList<RawEntryList<i64>>,
) -> FormatResult<BTreeMap<String, VersionVector>> {
    let mut out = BTreeMap::new();
    for (field, vv_entries) in raw.0 {
        if !allowed_fields.contains(&field.as_str()) {
            return Err(FormatError::InvalidFieldName { kind, field });
        }
        let vv = decode_version_vector("covered_fields", vv_entries)?;
        if vv.is_empty() {
            return Err(FormatError::EmptyCoverageEntry {
                kind,
                entity_id: entity_id.to_string(),
                field,
            });
        }
        if out.insert(field.clone(), vv).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: field,
                path: format!("{kind}.{entity_id}.lifecycle"),
            });
        }
    }
    Ok(out)
}

fn decode_lifecycle(
    kind: &'static str,
    entity_id: &str,
    allowed_fields: &[&str],
    raw: WireFieldRegisterIn<WireLifecycleIn>,
) -> FormatResult<FieldRegister<LifecycleState>> {
    decode_register(entity_id, "lifecycle", raw, |state| match state {
        WireLifecycleIn::Alive { suppressed_fields } => {
            let suppressed =
                decode_covered_fields(kind, entity_id, allowed_fields, suppressed_fields)?;
            Ok(LifecycleState::alive_carrying(suppressed))
        }
        WireLifecycleIn::Deleted { covered_fields } => {
            let covered = decode_covered_fields(kind, entity_id, allowed_fields, covered_fields)?;
            Ok(LifecycleState::deleted(covered))
        }
    })
}

fn decode_content_ref(raw: WireContentRefIn) -> FormatResult<ContentRef> {
    let digest = Sha256Digest::parse_canonical(&raw.digest)?;
    let byte_length = parse_positive_i64("byte_length", raw.byte_length)?;
    validate_media_type(&raw.media_type)?;
    Ok(ContentRef::new(
        digest.as_prefixed_str(),
        byte_length,
        raw.media_type,
    )?)
}

fn decode_chunk_ref(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_kind: ChunkKind,
    raw: WireObjectRef,
) -> FormatResult<ChunkRef> {
    let byte_length = parse_positive_i64("chunk.byte_length", raw.byte_length)?;
    if byte_length > super::MAX_METADATA_OBJECT_BYTES as u64 {
        return Err(FormatError::MetadataObjectTooLarge {
            actual: byte_length as usize,
            max: super::MAX_METADATA_OBJECT_BYTES,
        });
    }
    let digest = Sha256Digest::parse_canonical(&raw.digest)?;
    let parsed_key = ObjectKey::parse(&raw.object_key)?;
    let expected_key =
        ObjectKey::chunk(expected_library.clone(), expected_writer, expected_kind, digest.clone());
    if parsed_key != expected_key {
        if parsed_key.library_id() != expected_library {
            return Err(FormatError::CrossLibraryObject {
                expected: expected_library.as_str().to_string(),
                actual: parsed_key.library_id().as_str().to_string(),
                object_key: raw.object_key,
            });
        }
        if let ObjectKey::Chunk { writer_id, .. } = &parsed_key {
            if *writer_id != expected_writer {
                return Err(FormatError::CrossWriterObject {
                    expected: expected_writer,
                    actual: *writer_id,
                    object_key: raw.object_key,
                });
            }
        }
        return Err(FormatError::MisplacedObject {
            expected_key: expected_key.as_str(),
            actual_key: raw.object_key,
        });
    }
    Ok(ChunkRef {
        object_key: expected_key,
        digest,
        byte_length,
    })
}

fn decode_blob_ref(expected_library: &LibraryId, raw: WireObjectRef) -> FormatResult<BlobRef> {
    let byte_length = parse_positive_i64("blob.byte_length", raw.byte_length)?;
    let digest = Sha256Digest::parse_canonical(&raw.digest)?;
    let parsed_key = ObjectKey::parse(&raw.object_key)?;
    let expected_key = ObjectKey::blob(expected_library.clone(), digest.clone());
    if parsed_key != expected_key {
        if parsed_key.library_id() != expected_library {
            return Err(FormatError::CrossLibraryObject {
                expected: expected_library.as_str().to_string(),
                actual: parsed_key.library_id().as_str().to_string(),
                object_key: raw.object_key,
            });
        }
        return Err(FormatError::MisplacedObject {
            expected_key: expected_key.as_str(),
            actual_key: raw.object_key,
        });
    }
    Ok(BlobRef {
        object_key: expected_key,
        digest,
        byte_length,
    })
}

/// Strictly decode and validate a manifest stored at `actual_key` for
/// `expected_library` (and optional `expected_writer`).
pub fn decode_manifest(
    expected_library: &LibraryId,
    expected_writer: Option<WriterId>,
    actual_key: &ObjectKey,
    bytes: &[u8],
) -> FormatResult<LibraryManifest> {
    let (key_library, key_writer, key_generation) = match actual_key {
        ObjectKey::Manifest {
            library_id,
            writer_id,
            generation,
        } => (library_id, *writer_id, *generation),
        other => {
            return Err(FormatError::InvalidObjectKey {
                raw: other.as_str(),
                reason: "expected a manifest object key",
            });
        }
    };

    if key_library != expected_library {
        return Err(FormatError::CrossLibraryObject {
            expected: expected_library.as_str().to_string(),
            actual: key_library.as_str().to_string(),
            object_key: actual_key.as_str(),
        });
    }
    if let Some(expected_w) = expected_writer {
        if key_writer != expected_w {
            return Err(FormatError::CrossWriterObject {
                expected: expected_w,
                actual: key_writer,
                object_key: actual_key.as_str(),
            });
        }
    }

    let raw: WireManifestIn = parse_strict_typed(bytes)?;

    let format_version = verify_format_version(raw.format_version)?;
    let protection_mode = ProtectionMode::parse(&raw.protection_mode)?;
    let library_id = LibraryId::parse(raw.library_id)?;
    if library_id != *expected_library {
        return Err(FormatError::CrossLibraryObject {
            expected: expected_library.as_str().to_string(),
            actual: library_id.as_str().to_string(),
            object_key: actual_key.as_str(),
        });
    }
    let writer_id = validate_writer_id_canonical(&raw.writer_id)?;
    if writer_id != key_writer {
        return Err(FormatError::CrossWriterObject {
            expected: key_writer,
            actual: writer_id,
            object_key: actual_key.as_str(),
        });
    }
    let generation = parse_positive_i64("generation", raw.generation)?;
    if generation != key_generation {
        let expected_key = ObjectKey::manifest(library_id.clone(), writer_id, generation)?;
        return Err(FormatError::MisplacedObject {
            expected_key: expected_key.as_str(),
            actual_key: actual_key.as_str(),
        });
    }

    let catalog = raw
        .chunks
        .catalog
        .map(|r| decode_chunk_ref(&library_id, writer_id, ChunkKind::Catalog, r))
        .transpose()?;
    let reading_state = raw
        .chunks
        .reading_state
        .map(|r| decode_chunk_ref(&library_id, writer_id, ChunkKind::ReadingState, r))
        .transpose()?;
    let annotations = raw
        .chunks
        .annotations
        .map(|r| decode_chunk_ref(&library_id, writer_id, ChunkKind::Annotations, r))
        .transpose()?;
    let orphan_chat_messages = raw
        .chunks
        .orphan_chat_messages
        .map(|r| decode_chunk_ref(&library_id, writer_id, ChunkKind::OrphanChatMessages, r))
        .transpose()?;

    let mut chat_histories = BTreeMap::new();
    for (book_id, raw_ref) in raw.chunks.chat_histories.0 {
        validate_entity_id("book", &book_id)?;
        let chunk_ref = decode_chunk_ref(&library_id, writer_id, ChunkKind::ChatHistory, raw_ref)?;
        if chat_histories.insert(book_id.clone(), chunk_ref).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: book_id,
                path: "chunks.chat_histories".to_string(),
            });
        }
    }

    let mut blobs = Vec::with_capacity(raw.blobs.len());
    let mut prev_digest: Option<Sha256Digest> = None;
    for raw_blob in raw.blobs {
        let blob_ref = decode_blob_ref(&library_id, raw_blob)?;
        if let Some(prev) = &prev_digest {
            if blob_ref.digest <= *prev {
                return Err(FormatError::ManifestBlobsUnsortedOrDuplicate {
                    digest: blob_ref.digest.as_prefixed_str(),
                });
            }
        }
        prev_digest = Some(blob_ref.digest.clone());
        blobs.push(blob_ref);
    }

    Ok(LibraryManifest {
        format_version,
        protection_mode,
        library_id,
        writer_id,
        generation,
        chunks: ManifestChunks {
            catalog,
            reading_state,
            annotations,
            chat_histories,
            orphan_chat_messages,
        },
        blobs,
    })
}

/// Strictly verify and decode a `catalog` chunk against its manifest `ChunkRef`.
pub fn decode_catalog_chunk(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_ref: &ChunkRef,
    bytes: &[u8],
) -> FormatResult<CatalogChunk> {
    verify_chunk_ref_key(
        expected_library,
        expected_writer,
        ChunkKind::Catalog,
        expected_ref,
    )?;
    verify_raw_bytes(
        &expected_ref.object_key,
        expected_ref.byte_length,
        &expected_ref.digest,
        bytes,
    )?;
    let raw: WireCatalogChunkIn = parse_strict_typed(bytes)?;
    let protection_mode = check_envelope_identity(
        &expected_ref.object_key,
        expected_library,
        expected_writer,
        ChunkKind::Catalog,
        ChunkEnvelopeHeader {
            format_version: raw.format_version,
            protection_mode: &raw.protection_mode,
            library_id: &raw.library_id,
            writer_id: &raw.writer_id,
            chunk_kind: &raw.chunk_kind,
        },
    )?;

    let mut books = BTreeMap::new();
    for (book_key, raw_book) in raw.books.0 {
        validate_entity_id("book", &book_key)?;
        validate_entity_id("book", &raw_book.id)?;
        if raw_book.id != book_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::EntityAnchorMismatch {
                    kind: "book",
                    id: book_key,
                },
            ));
        }
        let record = BookRecord {
            id: raw_book.id,
            format: raw_book.format,
            file_ref: decode_content_ref(raw_book.file_ref)?,
            cover_ref: raw_book.cover_ref.map(decode_content_ref).transpose()?,
            created_at: raw_book.created_at,
            lifecycle: decode_lifecycle("book", &book_key, BOOK_COVERED_FIELDS, raw_book.lifecycle)?,
            title: decode_register(&book_key, "book.title", raw_book.title, Ok)?,
            author: decode_register(&book_key, "book.author", raw_book.author, Ok)?,
            description: decode_register(&book_key, "book.description", raw_book.description, Ok)?,
            genre: decode_register(&book_key, "book.genre", raw_book.genre, Ok)?,
        };
        record.validate()?;
        if books.insert(book_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: book_key,
                path: "books".to_string(),
            });
        }
    }

    let mut collections = BTreeMap::new();
    for (col_key, raw_col) in raw.collections.0 {
        validate_entity_id("collection", &col_key)?;
        validate_entity_id("collection", &raw_col.id)?;
        if raw_col.id != col_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::EntityAnchorMismatch {
                    kind: "collection",
                    id: col_key,
                },
            ));
        }
        let record = CollectionRecord {
            id: raw_col.id,
            created_at: raw_col.created_at,
            lifecycle: decode_lifecycle(
                "collection",
                &col_key,
                COLLECTION_COVERED_FIELDS,
                raw_col.lifecycle,
            )?,
            name: decode_register(&col_key, "collection.name", raw_col.name, Ok)?,
            sort_order: decode_register(
                &col_key,
                "collection.sort_order",
                raw_col.sort_order,
                |v| {
                    i32::try_from(v).map_err(|_| FormatError::IntegerOutOfBounds {
                        field: "collection.sort_order",
                        detail: format!("{v} outside i32 range"),
                    })
                },
            )?,
        };
        record.validate()?;
        if collections.insert(col_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: col_key,
                path: "collections".to_string(),
            });
        }
    }

    let mut collection_memberships = BTreeMap::new();
    for (col_key, raw_books) in raw.collection_memberships.0 {
        validate_entity_id("collection", &col_key)?;
        if raw_books.0.is_empty() {
            return Err(FormatError::EmptyCollectionMembershipGroup {
                collection_id: col_key,
            });
        }
        let mut inner = BTreeMap::new();
        for (book_key, raw_member) in raw_books.0 {
            validate_entity_id("book", &book_key)?;
            validate_entity_id("collection", &raw_member.collection_id)?;
            validate_entity_id("book", &raw_member.book_id)?;
            if raw_member.collection_id != col_key || raw_member.book_id != book_key {
                return Err(FormatError::MergeValidation(
                    crate::sync::merge::MergeError::MembershipKeyMismatch {
                        collection_id: col_key,
                        book_id: book_key,
                    },
                ));
            }
            let pair_id = format!("{col_key}:{book_key}");
            let record = CollectionMembershipRecord {
                collection_id: raw_member.collection_id,
                book_id: raw_member.book_id,
                state: decode_register(
                    &pair_id,
                    "collection_membership.state",
                    raw_member.state,
                    Ok,
                )?,
            };
            record.validate()?;
            if inner.insert(book_key.clone(), record).is_some() {
                return Err(FormatError::DuplicateJsonKey {
                    key: book_key,
                    path: format!("collection_memberships.{col_key}"),
                });
            }
        }
        if collection_memberships
            .insert(col_key.clone(), inner)
            .is_some()
        {
            return Err(FormatError::DuplicateJsonKey {
                key: col_key,
                path: "collection_memberships".to_string(),
            });
        }
    }

    if books.is_empty() && collections.is_empty() && collection_memberships.is_empty() {
        return Err(FormatError::EmptyChunkPayload {
            chunk_kind: ChunkKind::Catalog,
            object_key: expected_ref.object_key.as_str(),
        });
    }

    let _ = collect_all_book_blob_lengths(&books)?;

    Ok(CatalogChunk {
        protection_mode,
        library_id: expected_library.clone(),
        writer_id: expected_writer,
        books,
        collections,
        collection_memberships,
    })
}

/// Strictly verify and decode a `reading_state` chunk against its manifest `ChunkRef`.
pub fn decode_reading_state_chunk(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_ref: &ChunkRef,
    bytes: &[u8],
) -> FormatResult<ReadingStateChunk> {
    verify_chunk_ref_key(
        expected_library,
        expected_writer,
        ChunkKind::ReadingState,
        expected_ref,
    )?;
    verify_raw_bytes(
        &expected_ref.object_key,
        expected_ref.byte_length,
        &expected_ref.digest,
        bytes,
    )?;
    let raw: WireReadingStateChunkIn = parse_strict_typed(bytes)?;
    let protection_mode = check_envelope_identity(
        &expected_ref.object_key,
        expected_library,
        expected_writer,
        ChunkKind::ReadingState,
        ChunkEnvelopeHeader {
            format_version: raw.format_version,
            protection_mode: &raw.protection_mode,
            library_id: &raw.library_id,
            writer_id: &raw.writer_id,
            chunk_kind: &raw.chunk_kind,
        },
    )?;

    let mut reading_states = BTreeMap::new();
    for (book_key, raw_rs) in raw.reading_states.0 {
        validate_entity_id("book", &book_key)?;
        validate_entity_id("book", &raw_rs.book_id)?;
        if raw_rs.book_id != book_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::BookIdMismatch {
                    expected: book_key,
                    actual: raw_rs.book_id,
                },
            ));
        }
        let position = decode_register(
            &book_key,
            "reading_state.position",
            raw_rs.position,
            |pos| {
                let progress = u8::try_from(pos.progress).map_err(|_| {
                    FormatError::IntegerOutOfBounds {
                        field: "reading_state.progress",
                        detail: format!("{} outside 0..=100", pos.progress),
                    }
                })?;
                Ok(ReadingPosition::new(pos.status, progress, pos.locator)?)
            },
        )?;
        let record = ReadingStateRecord::new(raw_rs.book_id, position)?;
        if reading_states.insert(book_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: book_key,
                path: "reading_states".to_string(),
            });
        }
    }

    if reading_states.is_empty() {
        return Err(FormatError::EmptyChunkPayload {
            chunk_kind: ChunkKind::ReadingState,
            object_key: expected_ref.object_key.as_str(),
        });
    }

    Ok(ReadingStateChunk {
        protection_mode,
        library_id: expected_library.clone(),
        writer_id: expected_writer,
        reading_states,
    })
}

/// Strictly verify and decode an `annotations` chunk against its manifest `ChunkRef`.
pub fn decode_annotations_chunk(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_ref: &ChunkRef,
    bytes: &[u8],
) -> FormatResult<AnnotationsChunk> {
    verify_chunk_ref_key(
        expected_library,
        expected_writer,
        ChunkKind::Annotations,
        expected_ref,
    )?;
    verify_raw_bytes(
        &expected_ref.object_key,
        expected_ref.byte_length,
        &expected_ref.digest,
        bytes,
    )?;
    let raw: WireAnnotationsChunkIn = parse_strict_typed(bytes)?;
    let protection_mode = check_envelope_identity(
        &expected_ref.object_key,
        expected_library,
        expected_writer,
        ChunkKind::Annotations,
        ChunkEnvelopeHeader {
            format_version: raw.format_version,
            protection_mode: &raw.protection_mode,
            library_id: &raw.library_id,
            writer_id: &raw.writer_id,
            chunk_kind: &raw.chunk_kind,
        },
    )?;

    let mut highlights = BTreeMap::new();
    for (hl_key, raw_hl) in raw.highlights.0 {
        validate_entity_id("highlight", &hl_key)?;
        validate_entity_id("highlight", &raw_hl.id)?;
        validate_entity_id("book", &raw_hl.book_id)?;
        if raw_hl.id != hl_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::HighlightAnchorMismatch { id: hl_key },
            ));
        }
        let record = HighlightRecord {
            id: raw_hl.id,
            book_id: raw_hl.book_id,
            cfi_range: raw_hl.cfi_range,
            text_content: raw_hl.text_content,
            created_at: raw_hl.created_at,
            lifecycle: decode_lifecycle(
                "highlight",
                &hl_key,
                HIGHLIGHT_COVERED_FIELDS,
                raw_hl.lifecycle,
            )?,
            color: decode_register(&hl_key, "highlight.color", raw_hl.color, Ok)?,
            note: decode_register(&hl_key, "highlight.note", raw_hl.note, Ok)?,
        };
        record.validate()?;
        if highlights.insert(hl_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: hl_key,
                path: "highlights".to_string(),
            });
        }
    }

    let mut bookmarks = BTreeMap::new();
    for (bm_key, raw_bm) in raw.bookmarks.0 {
        validate_entity_id("bookmark", &bm_key)?;
        validate_entity_id("bookmark", &raw_bm.id)?;
        validate_entity_id("book", &raw_bm.book_id)?;
        if raw_bm.id != bm_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::EntityAnchorMismatch {
                    kind: "bookmark",
                    id: bm_key,
                },
            ));
        }
        let record = BookmarkRecord {
            id: raw_bm.id,
            book_id: raw_bm.book_id,
            cfi: raw_bm.cfi,
            created_at: raw_bm.created_at,
            lifecycle: decode_lifecycle(
                "bookmark",
                &bm_key,
                BOOKMARK_COVERED_FIELDS,
                raw_bm.lifecycle,
            )?,
            label: decode_register(&bm_key, "bookmark.label", raw_bm.label, Ok)?,
        };
        record.validate()?;
        if bookmarks.insert(bm_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: bm_key,
                path: "bookmarks".to_string(),
            });
        }
    }

    let mut vocab_words = BTreeMap::new();
    for (vw_key, raw_vw) in raw.vocab_words.0 {
        validate_entity_id("vocab_word", &vw_key)?;
        validate_entity_id("vocab_word", &raw_vw.id)?;
        validate_entity_id("book", &raw_vw.book_id)?;
        if raw_vw.id != vw_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::EntityAnchorMismatch {
                    kind: "vocab_word",
                    id: vw_key,
                },
            ));
        }
        let base_count = parse_non_negative_i64("reviews.base_count", raw_vw.reviews.base_count)?;
        let mut writer_increments = BTreeMap::new();
        for (writer_str, count_i64) in raw_vw.reviews.writer_increments.0 {
            let writer = validate_writer_id_canonical(&writer_str)?;
            let count = parse_positive_i64("reviews.writer_increments", count_i64)?;
            if writer_increments.insert(writer, count).is_some() {
                return Err(FormatError::DuplicateJsonKey {
                    key: writer_str,
                    path: format!("vocab_words.{vw_key}.reviews.writer_increments"),
                });
            }
        }
        let reviews = ReviewCounter {
            base_count,
            writer_increments,
        };
        let total = reviews.total_checked(&vw_key)?;
        check_non_negative_u64("reviews.total", total)?;

        let record = VocabWordRecord {
            id: raw_vw.id,
            book_id: raw_vw.book_id,
            word: raw_vw.word,
            definition: raw_vw.definition,
            context_sentence: raw_vw.context_sentence,
            context_explanation: raw_vw.context_explanation,
            cfi: raw_vw.cfi,
            created_at: raw_vw.created_at,
            lifecycle: decode_lifecycle(
                "vocab_word",
                &vw_key,
                VOCAB_COVERED_FIELDS,
                raw_vw.lifecycle,
            )?,
            schedule: decode_register(
                &vw_key,
                "vocab_word.schedule",
                raw_vw.schedule,
                |s| {
                    Ok(VocabSchedule {
                        mastery: s.mastery,
                        next_review_at: s.next_review_at,
                    })
                },
            )?,
            reviews,
        };
        record.validate()?;
        if vocab_words.insert(vw_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: vw_key,
                path: "vocab_words".to_string(),
            });
        }
    }

    if highlights.is_empty() && bookmarks.is_empty() && vocab_words.is_empty() {
        return Err(FormatError::EmptyChunkPayload {
            chunk_kind: ChunkKind::Annotations,
            object_key: expected_ref.object_key.as_str(),
        });
    }

    Ok(AnnotationsChunk {
        protection_mode,
        library_id: expected_library.clone(),
        writer_id: expected_writer,
        highlights,
        bookmarks,
        vocab_words,
    })
}

fn decode_chat_message_record(
    msg_key: &str,
    raw_msg: WireChatMessageRecordIn,
) -> FormatResult<ChatMessageRecord> {
    validate_entity_id("chat_message", msg_key)?;
    validate_entity_id("chat_message", &raw_msg.id)?;
    validate_entity_id("chat", &raw_msg.chat_id)?;
    if raw_msg.id != msg_key {
        return Err(FormatError::MergeValidation(
            crate::sync::merge::MergeError::EntityAnchorMismatch {
                kind: "chat_message",
                id: msg_key.to_string(),
            },
        ));
    }
    let order = parse_positive_i64("chat_message.order", raw_msg.order)?;
    let record = ChatMessageRecord {
        id: raw_msg.id,
        chat_id: raw_msg.chat_id,
        role: raw_msg.role,
        content: raw_msg.content,
        context: raw_msg.context,
        metadata: raw_msg.metadata,
        order,
        created_at: raw_msg.created_at,
        lifecycle: decode_lifecycle(
            "chat_message",
            msg_key,
            CHAT_MESSAGE_COVERED_FIELDS,
            raw_msg.lifecycle,
        )?,
    };
    record.validate()?;
    Ok(record)
}

/// Strictly verify and decode one per-book `chat_history` chunk.
pub fn decode_chat_history_chunk(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_book_id: &str,
    expected_ref: &ChunkRef,
    bytes: &[u8],
) -> FormatResult<ChatHistoryChunk> {
    validate_entity_id("book", expected_book_id)?;
    verify_chunk_ref_key(
        expected_library,
        expected_writer,
        ChunkKind::ChatHistory,
        expected_ref,
    )?;
    verify_raw_bytes(
        &expected_ref.object_key,
        expected_ref.byte_length,
        &expected_ref.digest,
        bytes,
    )?;
    let raw: WireChatHistoryChunkIn = parse_strict_typed(bytes)?;
    let protection_mode = check_envelope_identity(
        &expected_ref.object_key,
        expected_library,
        expected_writer,
        ChunkKind::ChatHistory,
        ChunkEnvelopeHeader {
            format_version: raw.format_version,
            protection_mode: &raw.protection_mode,
            library_id: &raw.library_id,
            writer_id: &raw.writer_id,
            chunk_kind: &raw.chunk_kind,
        },
    )?;

    validate_entity_id("book", &raw.book_id)?;
    if raw.book_id != expected_book_id {
        return Err(FormatError::ChatBookIdMismatch {
            expected: expected_book_id.to_string(),
            actual: raw.book_id,
            object_key: expected_ref.object_key.as_str(),
        });
    }

    let mut chats = BTreeMap::new();
    for (chat_key, raw_chat) in raw.chats.0 {
        validate_entity_id("chat", &chat_key)?;
        validate_entity_id("chat", &raw_chat.id)?;
        validate_entity_id("book", &raw_chat.book_id)?;
        if raw_chat.id != chat_key {
            return Err(FormatError::MergeValidation(
                crate::sync::merge::MergeError::EntityAnchorMismatch {
                    kind: "chat",
                    id: chat_key,
                },
            ));
        }
        if raw_chat.book_id != expected_book_id {
            return Err(FormatError::ChatBookIdMismatch {
                expected: expected_book_id.to_string(),
                actual: raw_chat.book_id,
                object_key: expected_ref.object_key.as_str(),
            });
        }
        let record = ChatRecord {
            id: raw_chat.id,
            book_id: raw_chat.book_id,
            model: raw_chat.model,
            metadata: raw_chat.metadata,
            created_at: raw_chat.created_at,
            lifecycle: decode_lifecycle("chat", &chat_key, CHAT_COVERED_FIELDS, raw_chat.lifecycle)?,
            title: decode_register(&chat_key, "chat.title", raw_chat.title, Ok)?,
            pinned: decode_register(&chat_key, "chat.pinned", raw_chat.pinned, Ok)?,
        };
        record.validate()?;
        if chats.insert(chat_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: chat_key,
                path: "chats".to_string(),
            });
        }
    }

    if chats.is_empty() {
        return Err(FormatError::EmptyChunkPayload {
            chunk_kind: ChunkKind::ChatHistory,
            object_key: expected_ref.object_key.as_str(),
        });
    }

    let mut chat_messages = BTreeMap::new();
    for (msg_key, raw_msg) in raw.chat_messages.0 {
        let record = decode_chat_message_record(&msg_key, raw_msg)?;
        if !chats.contains_key(&record.chat_id) {
            return Err(FormatError::ChatMessageMissingParentInChunk {
                book_id: expected_book_id.to_string(),
                message_id: msg_key,
                chat_id: record.chat_id,
            });
        }
        if chat_messages.insert(msg_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: msg_key,
                path: "chat_messages".to_string(),
            });
        }
    }

    Ok(ChatHistoryChunk {
        protection_mode,
        library_id: expected_library.clone(),
        writer_id: expected_writer,
        book_id: raw.book_id,
        chats,
        chat_messages,
    })
}

/// Strictly verify and decode an `orphan_chat_messages` chunk.
pub fn decode_orphan_chat_messages_chunk(
    expected_library: &LibraryId,
    expected_writer: WriterId,
    expected_ref: &ChunkRef,
    bytes: &[u8],
) -> FormatResult<OrphanChatMessagesChunk> {
    verify_chunk_ref_key(
        expected_library,
        expected_writer,
        ChunkKind::OrphanChatMessages,
        expected_ref,
    )?;
    verify_raw_bytes(
        &expected_ref.object_key,
        expected_ref.byte_length,
        &expected_ref.digest,
        bytes,
    )?;
    let raw: WireOrphanChatMessagesChunkIn = parse_strict_typed(bytes)?;
    let protection_mode = check_envelope_identity(
        &expected_ref.object_key,
        expected_library,
        expected_writer,
        ChunkKind::OrphanChatMessages,
        ChunkEnvelopeHeader {
            format_version: raw.format_version,
            protection_mode: &raw.protection_mode,
            library_id: &raw.library_id,
            writer_id: &raw.writer_id,
            chunk_kind: &raw.chunk_kind,
        },
    )?;

    let mut chat_messages = BTreeMap::new();
    for (msg_key, raw_msg) in raw.chat_messages.0 {
        let record = decode_chat_message_record(&msg_key, raw_msg)?;
        if chat_messages.insert(msg_key.clone(), record).is_some() {
            return Err(FormatError::DuplicateJsonKey {
                key: msg_key,
                path: "chat_messages".to_string(),
            });
        }
    }

    if chat_messages.is_empty() {
        return Err(FormatError::EmptyChunkPayload {
            chunk_kind: ChunkKind::OrphanChatMessages,
            object_key: expected_ref.object_key.as_str(),
        });
    }

    Ok(OrphanChatMessagesChunk {
        protection_mode,
        library_id: expected_library.clone(),
        writer_id: expected_writer,
        chat_messages,
    })
}

/// Strictly verify immutable shared blob bytes against a manifest `BlobRef`
/// and the object key where the bytes were stored.
pub fn verify_blob_bytes(
    expected_library: &LibraryId,
    blob_ref: &BlobRef,
    actual_key: &ObjectKey,
    bytes: &[u8],
) -> FormatResult<()> {
    let expected_key = ObjectKey::blob(expected_library.clone(), blob_ref.digest.clone());
    if blob_ref.object_key != expected_key {
        return Err(FormatError::MisplacedObject {
            expected_key: expected_key.as_str(),
            actual_key: blob_ref.object_key.as_str(),
        });
    }
    if actual_key != &expected_key {
        if actual_key.library_id() != expected_library {
            return Err(FormatError::CrossLibraryObject {
                expected: expected_library.as_str().to_string(),
                actual: actual_key.library_id().as_str().to_string(),
                object_key: actual_key.as_str(),
            });
        }
        return Err(FormatError::MisplacedObject {
            expected_key: expected_key.as_str(),
            actual_key: actual_key.as_str(),
        });
    }
    verify_raw_bytes(actual_key, blob_ref.byte_length, &blob_ref.digest, bytes)?;
    check_blob_payload_allowed(actual_key, bytes)
}

/// Reconstruct and verify one complete writer generation into a normalized
/// `ReplicaState`.
///
/// Fails closed if the manifest or any referenced chunk is missing, malformed,
/// misplaced, cross-library, cross-writer, has a digest/length mismatch,
/// duplicates a record across chunks, misplaces an orphan chat message, or
/// disagrees with the required live-book blob inventory.
pub fn reconstruct_writer_generation<F>(
    expected_library: &LibraryId,
    expected_writer: Option<WriterId>,
    manifest_key: &ObjectKey,
    manifest_bytes: &[u8],
    mut fetch_chunk: F,
) -> FormatResult<ReconstructedGeneration>
where
    F: FnMut(&ObjectKey) -> Option<Vec<u8>>,
{
    let manifest = decode_manifest(expected_library, expected_writer, manifest_key, manifest_bytes)?;
    let mut state = ReplicaState::new();

    if let Some(ref catalog_ref) = manifest.chunks.catalog {
        let bytes = fetch_chunk(&catalog_ref.object_key).ok_or_else(|| {
            FormatError::MissingChunk {
                object_key: catalog_ref.object_key.as_str(),
            }
        })?;
        let chunk = decode_catalog_chunk(
            &manifest.library_id,
            manifest.writer_id,
            catalog_ref,
            &bytes,
        )?;
        if chunk.protection_mode != manifest.protection_mode {
            return Err(FormatError::ProtectionModeMismatch {
                object_key: catalog_ref.object_key.as_str(),
                expected: manifest.protection_mode,
                actual: chunk.protection_mode,
            });
        }
        state.books = chunk.books;
        state.collections = chunk.collections;
        state.collection_memberships = chunk.collection_memberships;
    }

    if let Some(ref rs_ref) = manifest.chunks.reading_state {
        let bytes = fetch_chunk(&rs_ref.object_key).ok_or_else(|| FormatError::MissingChunk {
            object_key: rs_ref.object_key.as_str(),
        })?;
        let chunk = decode_reading_state_chunk(
            &manifest.library_id,
            manifest.writer_id,
            rs_ref,
            &bytes,
        )?;
        if chunk.protection_mode != manifest.protection_mode {
            return Err(FormatError::ProtectionModeMismatch {
                object_key: rs_ref.object_key.as_str(),
                expected: manifest.protection_mode,
                actual: chunk.protection_mode,
            });
        }
        state.reading_states = chunk.reading_states;
    }

    if let Some(ref ann_ref) = manifest.chunks.annotations {
        let bytes = fetch_chunk(&ann_ref.object_key).ok_or_else(|| FormatError::MissingChunk {
            object_key: ann_ref.object_key.as_str(),
        })?;
        let chunk = decode_annotations_chunk(
            &manifest.library_id,
            manifest.writer_id,
            ann_ref,
            &bytes,
        )?;
        if chunk.protection_mode != manifest.protection_mode {
            return Err(FormatError::ProtectionModeMismatch {
                object_key: ann_ref.object_key.as_str(),
                expected: manifest.protection_mode,
                actual: chunk.protection_mode,
            });
        }
        state.highlights = chunk.highlights;
        state.bookmarks = chunk.bookmarks;
        state.vocab_words = chunk.vocab_words;
    }

    let mut seen_chat_ids: BTreeSet<String> = BTreeSet::new();
    let mut seen_message_ids: BTreeSet<String> = BTreeSet::new();

    for (book_id, chat_ref) in &manifest.chunks.chat_histories {
        let bytes = fetch_chunk(&chat_ref.object_key).ok_or_else(|| FormatError::MissingChunk {
            object_key: chat_ref.object_key.as_str(),
        })?;
        let chunk = decode_chat_history_chunk(
            &manifest.library_id,
            manifest.writer_id,
            book_id,
            chat_ref,
            &bytes,
        )?;
        if chunk.protection_mode != manifest.protection_mode {
            return Err(FormatError::ProtectionModeMismatch {
                object_key: chat_ref.object_key.as_str(),
                expected: manifest.protection_mode,
                actual: chunk.protection_mode,
            });
        }
        for (chat_id, chat) in chunk.chats {
            if !seen_chat_ids.insert(chat_id.clone()) {
                return Err(FormatError::DuplicateCrossChunkRecord {
                    kind: "chat",
                    id: chat_id,
                });
            }
            state.chats.insert(chat_id, chat);
        }
        for (msg_id, msg) in chunk.chat_messages {
            if !seen_message_ids.insert(msg_id.clone()) {
                return Err(FormatError::DuplicateCrossChunkRecord {
                    kind: "chat_message",
                    id: msg_id,
                });
            }
            state.chat_messages.insert(msg_id, msg);
        }
    }

    if let Some(ref orphan_ref) = manifest.chunks.orphan_chat_messages {
        let bytes =
            fetch_chunk(&orphan_ref.object_key).ok_or_else(|| FormatError::MissingChunk {
                object_key: orphan_ref.object_key.as_str(),
            })?;
        let chunk = decode_orphan_chat_messages_chunk(
            &manifest.library_id,
            manifest.writer_id,
            orphan_ref,
            &bytes,
        )?;
        if chunk.protection_mode != manifest.protection_mode {
            return Err(FormatError::ProtectionModeMismatch {
                object_key: orphan_ref.object_key.as_str(),
                expected: manifest.protection_mode,
                actual: chunk.protection_mode,
            });
        }
        for (msg_id, msg) in chunk.chat_messages {
            if seen_chat_ids.contains(&msg.chat_id) {
                return Err(FormatError::MisplacedOrphanChatMessage {
                    message_id: msg_id,
                    chat_id: msg.chat_id,
                });
            }
            if !seen_message_ids.insert(msg_id.clone()) {
                return Err(FormatError::DuplicateCrossChunkRecord {
                    kind: "chat_message",
                    id: msg_id,
                });
            }
            state.chat_messages.insert(msg_id, msg);
        }
    }

    state.normalize()?;

    // Verify manifest.blobs matches exact alive-book required blob inventory.
    let expected_blobs = required_live_blobs(&manifest.library_id, &state)?;
    if manifest.blobs != expected_blobs {
        return Err(FormatError::ManifestBlobInventoryMismatch {
            detail: format!(
                "manifest declares {} blob(s), reconstructed live library requires {} blob(s)",
                manifest.blobs.len(),
                expected_blobs.len()
            ),
        });
    }

    Ok(ReconstructedGeneration { manifest, state })
}
