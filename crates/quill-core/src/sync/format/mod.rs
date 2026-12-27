//! Versioned library wire format (`v2/libraries/<library-id>/`, #370 M3b/M4b).
//!
//! Defines the immutable writer generations, writer-owned metadata chunks,
//! shared content-addressed blobs, and fail-closed validation shared across
//! offline simulator tests (`ProtectionMode::UnencryptedTestDraft`) and
//! provider-managed cloud storage (`ProtectionMode::ProviderManaged`).
//!
//! `UnencryptedTestDraft` stays strictly test-only and is rejected outside the
//! offline simulator. `ProviderManaged` stores objects directly in the user's
//! cloud storage provider with no Quill-managed encryption key and no
//! end-to-end encryption claim, requiring explicit pre-upload disclosure before
//! production transfers are enabled. Unsupported protection modes, version
//! mismatches, and cross-mode mixing fail closed without fallback.

mod json_strict;
mod wire;

#[cfg(test)]
mod tests;

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::sync::merge::{AuthoringPair, MergeError, WriterId};

pub use json_strict::validate_strict_json_object;
pub(crate) use json_strict::{
    deserialize_strict, parse_strict_json_object, probe_strict_header,
};
pub use wire::{
    check_blob_payload_allowed, decode_annotations_chunk, decode_catalog_chunk,
    decode_chat_history_chunk, decode_manifest, decode_orphan_chat_messages_chunk,
    decode_reading_state_chunk, encode_writer_generation, encode_writer_generation_with_mode,
    reconstruct_writer_generation, validate_merged_state_wire_invariants, verify_blob_bytes,
    AnnotationsChunk, BlobRef, CatalogChunk, ChatHistoryChunk, ChunkRef, EncodedChunk,
    EncodedGeneration, LibraryManifest, ManifestChunks, OrphanChatMessagesChunk, ReadingStateChunk,
    ReconstructedGeneration,
};

pub(crate) fn verify_format_version(version: i64) -> FormatResult<u32> {
    if version != i64::from(FORMAT_VERSION) {
        return Err(FormatError::UnsupportedFormatVersion { version });
    }
    Ok(FORMAT_VERSION)
}

/// Current draft wire format version under `v2/libraries/<library-id>/`.
pub const FORMAT_VERSION: u32 = 2;

/// Explicit wire protection mode for synthetic unencrypted offline test objects.
/// Makes no encryption or cloud provider claim; unsupported modes fail closed.
pub const PROTECTION_MODE_UNENCRYPTED_TEST_DRAFT: &str = "unencrypted_test_draft";

/// Interoperable production wire protection mode for provider-managed storage
/// (iCloud Drive first, later Google Drive). Uses no Quill-managed encryption
/// key and makes no end-to-end encryption claim.
pub const PROTECTION_MODE_PROVIDER_MANAGED: &str = "provider_managed";

/// Stable identifier for the mandatory pre-upload disclosure required before
/// enabling `provider_managed` transfers in desktop UI (M5b) and iOS (I2).
pub const PROVIDER_MANAGED_DISCLOSURE_ID: &str = "quill.sync.provider_managed.no_quill_e2ee.v1";

/// Required pre-upload disclosure text making clear that Quill itself does not
/// encrypt synced books, covers, notes, or chats.
pub const PROVIDER_MANAGED_DISCLOSURE_TEXT: &str = "Quill does not encrypt your books, covers, notes, or chats before uploading them. Synced library objects are stored directly in your cloud storage provider under provider-managed storage, with no Quill-managed encryption key or end-to-end encryption claim.";

/// Maximum unsigned wire integer representable exactly across Rust (`u64`/`i64`),
/// Swift (`UInt64`/`Int64`/`NSNumber`), and SQLite (`INTEGER`).
pub const MAX_WIRE_INT: u64 = i64::MAX as u64;

/// Maximum UTF-8 byte length of any wire library or entity identifier.
pub const MAX_WIRE_ID_LEN: usize = 128;

/// Maximum UTF-8 byte length of a `ContentRef::media_type` value.
pub const MAX_MEDIA_TYPE_LEN: usize = 128;

/// Defensive upper bound for a single metadata JSON object (manifest or chunk).
pub const MAX_METADATA_OBJECT_BYTES: usize = 32 * 1024 * 1024;

/// Maximum JSON container nesting depth accepted by the strict wire decoder.
pub const MAX_JSON_DEPTH: usize = 32;

const SHA256_PREFIX: &str = "sha256:";
const SHA256_PATH_PREFIX: &str = "sha256-";
const SHA256_HEX_LEN: usize = 64;
const GENERATION_DIGITS: usize = 20;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FormatError {
    #[error("unsupported sync format version: {version} (expected {FORMAT_VERSION})")]
    UnsupportedFormatVersion { version: i64 },
    #[error("unsupported protection mode: {mode:?}")]
    UnsupportedProtectionMode { mode: String },
    #[error("protection mode mismatch at {object_key}: expected {expected}, got {actual}")]
    ProtectionModeMismatch {
        object_key: String,
        expected: ProtectionMode,
        actual: ProtectionMode,
    },
    #[error("metadata object is not valid UTF-8")]
    InvalidUtf8,
    #[error("metadata object size {actual} exceeds limit {max}")]
    MetadataObjectTooLarge { actual: usize, max: usize },
    #[error("JSON nesting depth exceeds limit {max}")]
    JsonDepthExceeded { max: usize },
    #[error("malformed JSON payload: {detail}")]
    MalformedJson { detail: String },
    #[error("duplicate JSON key {key:?} at {path}")]
    DuplicateJsonKey { key: String, path: String },
    #[error("non-integer JSON number {raw:?} at {path}")]
    NonIntegerJsonNumber { raw: String, path: String },
    #[error("integer out of bounds for {field}: {detail}")]
    IntegerOutOfBounds { field: &'static str, detail: String },
    #[error("value for {field} must be strictly positive (>= 1)")]
    NonPositiveValue { field: &'static str },
    #[error("generation overflow advancing past {current}")]
    GenerationOverflow { current: u64 },
    #[error("invalid library id: {raw:?}")]
    InvalidLibraryId { raw: String },
    #[error("invalid canonical writer UUID: {raw:?}")]
    InvalidWriterId { raw: String },
    #[error("invalid {kind} wire id: {raw:?}")]
    InvalidEntityId { kind: &'static str, raw: String },
    #[error("invalid lifecycle field name {field:?} for {kind}")]
    InvalidFieldName { kind: &'static str, field: String },
    #[error("invalid canonical SHA-256 digest: {raw:?}")]
    InvalidDigest { raw: String },
    #[error("invalid media_type: {raw:?}")]
    InvalidMediaType { raw: String },
    #[error("invalid object key {raw:?}: {reason}")]
    InvalidObjectKey { raw: String, reason: &'static str },
    #[error("byte length mismatch for {object_key}: expected {expected}, got {actual}")]
    ByteLengthMismatch {
        object_key: String,
        expected: u64,
        actual: u64,
    },
    #[error("SHA-256 digest mismatch for {object_key}: expected {expected}, got {actual}")]
    DigestMismatch {
        object_key: String,
        expected: String,
        actual: String,
    },
    #[error("cross-library object at {object_key}: expected library {expected:?}, got {actual:?}")]
    CrossLibraryObject {
        expected: String,
        actual: String,
        object_key: String,
    },
    #[error("cross-writer object at {object_key}: expected writer {expected}, got {actual}")]
    CrossWriterObject {
        expected: WriterId,
        actual: WriterId,
        object_key: String,
    },
    #[error("misplaced object: expected key {expected_key:?}, got {actual_key:?}")]
    MisplacedObject {
        expected_key: String,
        actual_key: String,
    },
    #[error("chunk kind mismatch at {object_key}: expected {expected}, got {actual}")]
    ChunkKindMismatch {
        expected: ChunkKind,
        actual: ChunkKind,
        object_key: String,
    },
    #[error("chat chunk book_id mismatch at {object_key}: expected {expected:?}, got {actual:?}")]
    ChatBookIdMismatch {
        expected: String,
        actual: String,
        object_key: String,
    },
    #[error("duplicate {kind} record {id:?} across metadata chunks")]
    DuplicateCrossChunkRecord { kind: &'static str, id: String },
    #[error("orphan chat message {message_id:?} references existing chat {chat_id:?}")]
    MisplacedOrphanChatMessage { message_id: String, chat_id: String },
    #[error("chat message {message_id:?} in chunk for book {book_id:?} references unknown chat {chat_id:?}")]
    ChatMessageMissingParentInChunk {
        book_id: String,
        message_id: String,
        chat_id: String,
    },
    #[error("duplicate authoring pair {author} on {field} for {entity_id:?}")]
    DuplicateAuthoringPair {
        entity_id: String,
        field: &'static str,
        author: AuthoringPair,
    },
    #[error("candidates on {field} for {entity_id:?} are not in canonical descending author order")]
    UnsortedCandidates {
        entity_id: String,
        field: &'static str,
    },
    #[error("wire register on {field} for {entity_id:?} contains superseded candidate {author}")]
    SupersededWireCandidate {
        entity_id: String,
        field: &'static str,
        author: AuthoringPair,
    },
    #[error("chunk {chunk_kind} at {object_key} must not be empty")]
    EmptyChunkPayload {
        chunk_kind: ChunkKind,
        object_key: String,
    },
    #[error("empty version vector for lifecycle field {field:?} on {kind} {entity_id:?}")]
    EmptyCoverageEntry {
        kind: &'static str,
        entity_id: String,
        field: String,
    },
    #[error("empty book map for collection_memberships[{collection_id:?}]")]
    EmptyCollectionMembershipGroup { collection_id: String },
    #[error("manifest blobs must be strictly ascending with unique digests (problem at {digest})")]
    ManifestBlobsUnsortedOrDuplicate { digest: String },
    #[error("conflicting byte lengths for digest {digest}: {first} vs {second}")]
    ConflictingBlobLength {
        digest: String,
        first: u64,
        second: u64,
    },
    #[error("manifest blob inventory mismatch: {detail}")]
    ManifestBlobInventoryMismatch { detail: String },
    #[error("forbidden {kind} header in blob payload at {object_key}")]
    ForbiddenDatabaseBlob {
        object_key: String,
        kind: &'static str,
    },
    #[error("missing referenced chunk object: {object_key}")]
    MissingChunk { object_key: String },
    #[error("merge validation failed: {0}")]
    MergeValidation(#[from] MergeError),
}

pub type FormatResult<T> = Result<T, FormatError>;

/// Explicit protection mode declared in every v2 manifest and metadata chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtectionMode {
    /// Synthetic unencrypted offline interoperability draft only.
    UnencryptedTestDraft,
    /// Interoperable provider-managed cloud storage mode with no Quill
    /// encryption key and no end-to-end encryption claim.
    ProviderManaged,
}

impl ProtectionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnencryptedTestDraft => PROTECTION_MODE_UNENCRYPTED_TEST_DRAFT,
            Self::ProviderManaged => PROTECTION_MODE_PROVIDER_MANAGED,
        }
    }

    pub fn parse(raw: &str) -> FormatResult<Self> {
        match raw {
            PROTECTION_MODE_UNENCRYPTED_TEST_DRAFT => Ok(Self::UnencryptedTestDraft),
            PROTECTION_MODE_PROVIDER_MANAGED => Ok(Self::ProviderManaged),
            other => Err(FormatError::UnsupportedProtectionMode {
                mode: other.to_string(),
            }),
        }
    }
}

impl fmt::Display for ProtectionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical SHA-256 digest (`sha256:<64 lowercase hex>` in JSON,
/// `sha256-<64 lowercase hex>` in filesystem-safe object keys).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest {
    bytes: [u8; 32],
}

impl Sha256Digest {
    pub fn from_bytes(data: &[u8]) -> Self {
        let digest = Sha256::digest(data);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Self { bytes }
    }

    pub fn parse_canonical(raw: &str) -> FormatResult<Self> {
        let Some(hex) = raw.strip_prefix(SHA256_PREFIX) else {
            return Err(FormatError::InvalidDigest {
                raw: raw.to_string(),
            });
        };
        Self::parse_lowercase_hex(hex, raw)
    }

    pub fn parse_path_segment(raw: &str) -> FormatResult<Self> {
        let Some(hex) = raw.strip_prefix(SHA256_PATH_PREFIX) else {
            return Err(FormatError::InvalidDigest {
                raw: raw.to_string(),
            });
        };
        Self::parse_lowercase_hex(hex, raw)
    }

    fn parse_lowercase_hex(hex: &str, original: &str) -> FormatResult<Self> {
        let raw_bytes = hex.as_bytes();
        if raw_bytes.len() != SHA256_HEX_LEN {
            return Err(FormatError::InvalidDigest {
                raw: original.to_string(),
            });
        }
        let mut out = [0u8; 32];
        for (idx, chunk) in raw_bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = decode_lower_hex_nibble(chunk[0]).ok_or_else(|| {
                FormatError::InvalidDigest {
                    raw: original.to_string(),
                }
            })?;
            let lo = decode_lower_hex_nibble(chunk[1]).ok_or_else(|| {
                FormatError::InvalidDigest {
                    raw: original.to_string(),
                }
            })?;
            out[idx] = (hi << 4) | lo;
        }
        Ok(Self { bytes: out })
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    pub fn hex(&self) -> String {
        let mut out = String::with_capacity(SHA256_HEX_LEN);
        for byte in &self.bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    pub fn as_prefixed_str(&self) -> String {
        let mut out = String::with_capacity(SHA256_PREFIX.len() + SHA256_HEX_LEN);
        out.push_str(SHA256_PREFIX);
        for byte in &self.bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    pub fn path_segment(&self) -> String {
        let mut out = String::with_capacity(SHA256_PATH_PREFIX.len() + SHA256_HEX_LEN);
        out.push_str(SHA256_PATH_PREFIX);
        for byte in &self.bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_prefixed_str())
    }
}

fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Validated lowercase ASCII library identifier (`[a-z0-9][a-z0-9_-]{0,127}`).
///
/// Lowercase-only because `<library-id>` is a directory segment in
/// `v2/libraries/<library-id>/` on case-insensitive filesystems (APFS/NTFS).
/// Never normalized or rewritten on decode; deserialization routes through
/// `LibraryId::parse` so invalid IDs cannot be constructed via Serde.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct LibraryId(String);

impl<'de> Deserialize<'de> for LibraryId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(serde::de::Error::custom)
    }
}

impl LibraryId {
    pub fn parse(raw: impl Into<String>) -> FormatResult<Self> {
        let raw = raw.into();
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_WIRE_ID_LEN {
            return Err(FormatError::InvalidLibraryId { raw });
        }
        if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
            return Err(FormatError::InvalidLibraryId { raw });
        }
        if !bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        {
            return Err(FormatError::InvalidLibraryId { raw });
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LibraryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validate any entity ID or cross-record reference on the wire.
///
/// Accepts `[A-Za-z0-9][A-Za-z0-9_-]{0,127}`: compatible with desktop lowercase
/// UUIDs, iOS uppercase `UUID().uuidString` IDs, ULIDs, and all M2 fixtures,
/// while ruling out non-ASCII Unicode (preventing Swift NFC/NFD dictionary key
/// collisions), whitespace, control characters, and path separators. Never
/// normalizes or rewrites the input.
pub fn validate_entity_id(kind: &'static str, raw: &str) -> FormatResult<()> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_WIRE_ID_LEN {
        return Err(FormatError::InvalidEntityId {
            kind,
            raw: raw.to_string(),
        });
    }
    if !matches!(bytes[0], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9') {
        return Err(FormatError::InvalidEntityId {
            kind,
            raw: raw.to_string(),
        });
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(FormatError::InvalidEntityId {
            kind,
            raw: raw.to_string(),
        });
    }
    Ok(())
}

/// Validate a canonical lowercase hyphenated UUID wire `writer_id` without
/// normalizing uppercase hex, braces, URNs, or unhyphenated forms.
pub fn validate_writer_id_canonical(raw: &str) -> FormatResult<WriterId> {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return Err(FormatError::InvalidWriterId {
            raw: raw.to_string(),
        });
    }
    for (idx, &byte) in bytes.iter().enumerate() {
        let is_hyphen_pos = matches!(idx, 8 | 13 | 18 | 23);
        if is_hyphen_pos {
            if byte != b'-' {
                return Err(FormatError::InvalidWriterId {
                    raw: raw.to_string(),
                });
            }
        } else if !matches!(byte, b'0'..=b'9' | b'a'..=b'f') {
            return Err(FormatError::InvalidWriterId {
                raw: raw.to_string(),
            });
        }
    }
    let uuid = Uuid::parse_str(raw).map_err(|_| FormatError::InvalidWriterId {
        raw: raw.to_string(),
    })?;
    Ok(WriterId::from_uuid(uuid))
}

/// Validate a canonical lowercase ASCII MIME `type/subtype` media type.
pub fn validate_media_type(raw: &str) -> FormatResult<()> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MEDIA_TYPE_LEN {
        return Err(FormatError::InvalidMediaType {
            raw: raw.to_string(),
        });
    }
    let Some((major, minor)) = raw.split_once('/') else {
        return Err(FormatError::InvalidMediaType {
            raw: raw.to_string(),
        });
    };
    if minor.contains('/') || !is_valid_mime_token(major) || !is_valid_mime_token(minor) {
        return Err(FormatError::InvalidMediaType {
            raw: raw.to_string(),
        });
    }
    Ok(())
}

fn is_valid_mime_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'+' | b'-'))
}

/// Validate a generation number is in `1..=MAX_WIRE_INT`.
pub fn validate_generation(generation: u64) -> FormatResult<u64> {
    if generation == 0 {
        return Err(FormatError::NonPositiveValue {
            field: "generation",
        });
    }
    if generation > MAX_WIRE_INT {
        return Err(FormatError::IntegerOutOfBounds {
            field: "generation",
            detail: format!("{generation} exceeds MAX_WIRE_INT ({MAX_WIRE_INT})"),
        });
    }
    Ok(generation)
}

/// Compute the next immutable generation number with checked overflow against
/// `MAX_WIRE_INT`.
pub fn next_generation(current: Option<u64>) -> FormatResult<u64> {
    match current {
        None => Ok(1),
        Some(0) => Err(FormatError::NonPositiveValue {
            field: "generation",
        }),
        Some(curr) => {
            if curr >= MAX_WIRE_INT {
                return Err(FormatError::GenerationOverflow { current: curr });
            }
            curr.checked_add(1)
                .filter(|&g| g <= MAX_WIRE_INT)
                .ok_or(FormatError::GenerationOverflow { current: curr })
        }
    }
}

/// Writer-owned metadata chunk categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChunkKind {
    Catalog,
    ReadingState,
    Annotations,
    ChatHistory,
    OrphanChatMessages,
}

impl ChunkKind {
    pub fn wire_name(&self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::ReadingState => "reading_state",
            Self::Annotations => "annotations",
            Self::ChatHistory => "chat_history",
            Self::OrphanChatMessages => "orphan_chat_messages",
        }
    }

    pub fn path_segment(&self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::ReadingState => "reading_state",
            Self::Annotations => "annotations",
            Self::ChatHistory => "chats",
            Self::OrphanChatMessages => "orphan_chats",
        }
    }

    pub fn parse_wire_name(raw: &str) -> Option<Self> {
        match raw {
            "catalog" => Some(Self::Catalog),
            "reading_state" => Some(Self::ReadingState),
            "annotations" => Some(Self::Annotations),
            "chat_history" => Some(Self::ChatHistory),
            "orphan_chat_messages" => Some(Self::OrphanChatMessages),
            _ => None,
        }
    }

    pub fn parse_path_segment(raw: &str) -> Option<Self> {
        match raw {
            "catalog" => Some(Self::Catalog),
            "reading_state" => Some(Self::ReadingState),
            "annotations" => Some(Self::Annotations),
            "chats" => Some(Self::ChatHistory),
            "orphan_chats" => Some(Self::OrphanChatMessages),
            _ => None,
        }
    }
}

impl fmt::Display for ChunkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_name())
    }
}

/// Canonical, filesystem-safe relative object key under
/// `v2/libraries/<library-id>/`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectKey {
    Manifest {
        library_id: LibraryId,
        writer_id: WriterId,
        generation: u64,
    },
    Chunk {
        library_id: LibraryId,
        writer_id: WriterId,
        kind: ChunkKind,
        digest: Sha256Digest,
    },
    Blob {
        library_id: LibraryId,
        digest: Sha256Digest,
    },
    MigrationBaseline {
        library_id: LibraryId,
        digest: Sha256Digest,
    },
}

impl ObjectKey {
    pub fn manifest(library_id: LibraryId, writer_id: WriterId, generation: u64) -> FormatResult<Self> {
        let generation = validate_generation(generation)?;
        Ok(Self::Manifest {
            library_id,
            writer_id,
            generation,
        })
    }

    pub fn chunk(
        library_id: LibraryId,
        writer_id: WriterId,
        kind: ChunkKind,
        digest: Sha256Digest,
    ) -> Self {
        Self::Chunk {
            library_id,
            writer_id,
            kind,
            digest,
        }
    }

    pub fn blob(library_id: LibraryId, digest: Sha256Digest) -> Self {
        Self::Blob { library_id, digest }
    }

    pub fn migration_baseline(library_id: LibraryId, digest: Sha256Digest) -> Self {
        Self::MigrationBaseline { library_id, digest }
    }

    pub fn library_prefix(library_id: &LibraryId) -> String {
        format!("v2/libraries/{}/", library_id.as_str())
    }

    pub fn migrations_prefix(library_id: &LibraryId) -> String {
        format!("v2/libraries/{}/migrations/", library_id.as_str())
    }

    pub fn writer_manifests_prefix(library_id: &LibraryId, writer_id: WriterId) -> String {
        format!(
            "v2/libraries/{}/writers/{}/manifests/",
            library_id.as_str(),
            writer_id
        )
    }

    pub fn library_id(&self) -> &LibraryId {
        match self {
            Self::Manifest { library_id, .. }
            | Self::Chunk { library_id, .. }
            | Self::Blob { library_id, .. }
            | Self::MigrationBaseline { library_id, .. } => library_id,
        }
    }

    pub fn as_str(&self) -> String {
        match self {
            Self::Manifest {
                library_id,
                writer_id,
                generation,
            } => format!(
                "v2/libraries/{}/writers/{}/manifests/{:020}.json",
                library_id.as_str(),
                writer_id,
                generation
            ),
            Self::Chunk {
                library_id,
                writer_id,
                kind,
                digest,
            } => format!(
                "v2/libraries/{}/writers/{}/chunks/{}/{}.json",
                library_id.as_str(),
                writer_id,
                kind.path_segment(),
                digest.path_segment()
            ),
            Self::Blob { library_id, digest } => format!(
                "v2/libraries/{}/blobs/{}",
                library_id.as_str(),
                digest.path_segment()
            ),
            Self::MigrationBaseline { library_id, digest } => format!(
                "v2/libraries/{}/migrations/{}.json",
                library_id.as_str(),
                digest.path_segment()
            ),
        }
    }

    pub fn parse(raw: &str) -> FormatResult<Self> {
        if raw.is_empty()
            || !raw.is_ascii()
            || raw.starts_with('/')
            || raw.ends_with('/')
            || raw.contains('\\')
            || raw.contains("//")
        {
            return Err(FormatError::InvalidObjectKey {
                raw: raw.to_string(),
                reason: "malformed path syntax",
            });
        }

        let segments: Vec<&str> = raw.split('/').collect();
        if segments.iter().any(|s| *s == "." || *s == ".." || s.is_empty()) {
            return Err(FormatError::InvalidObjectKey {
                raw: raw.to_string(),
                reason: "forbidden path segment",
            });
        }

        if segments.len() < 5 || segments[0] != "v2" || segments[1] != "libraries" {
            return Err(FormatError::InvalidObjectKey {
                raw: raw.to_string(),
                reason: "expected v2/libraries/<library-id>/... prefix",
            });
        }

        let library_id = LibraryId::parse(segments[2])?;

        match segments[3] {
            "blobs" => {
                if segments.len() != 5 {
                    return Err(FormatError::InvalidObjectKey {
                        raw: raw.to_string(),
                        reason: "expected v2/libraries/<library-id>/blobs/sha256-<hex>",
                    });
                }
                let digest = Sha256Digest::parse_path_segment(segments[4])?;
                Ok(Self::Blob { library_id, digest })
            }
            "migrations" => {
                if segments.len() != 5 {
                    return Err(FormatError::InvalidObjectKey {
                        raw: raw.to_string(),
                        reason: "expected v2/libraries/<library-id>/migrations/sha256-<hex>.json",
                    });
                }
                let Some(digest_seg) = segments[4].strip_suffix(".json") else {
                    return Err(FormatError::InvalidObjectKey {
                        raw: raw.to_string(),
                        reason: "migration baseline key must end with .json",
                    });
                };
                let digest = Sha256Digest::parse_path_segment(digest_seg)?;
                Ok(Self::MigrationBaseline { library_id, digest })
            }
            "writers" => {
                if segments.len() < 7 {
                    return Err(FormatError::InvalidObjectKey {
                        raw: raw.to_string(),
                        reason: "incomplete writer object path",
                    });
                }
                let writer_id = validate_writer_id_canonical(segments[4])?;
                match segments[5] {
                    "manifests" => {
                        if segments.len() != 7 {
                            return Err(FormatError::InvalidObjectKey {
                                raw: raw.to_string(),
                                reason: "unexpected trailing segments in manifest path",
                            });
                        }
                        let Some(digits) = segments[6].strip_suffix(".json") else {
                            return Err(FormatError::InvalidObjectKey {
                                raw: raw.to_string(),
                                reason: "manifest key must end with .json",
                            });
                        };
                        if digits.len() != GENERATION_DIGITS
                            || !digits.bytes().all(|b| b.is_ascii_digit())
                        {
                            return Err(FormatError::InvalidObjectKey {
                                raw: raw.to_string(),
                                reason: "manifest generation must be 20 zero-padded ASCII digits",
                            });
                        }
                        let generation: u64 = digits.parse().map_err(|_| {
                            FormatError::IntegerOutOfBounds {
                                field: "generation",
                                detail: format!("{digits} overflows u64"),
                            }
                        })?;
                        let generation = validate_generation(generation)?;
                        Ok(Self::Manifest {
                            library_id,
                            writer_id,
                            generation,
                        })
                    }
                    "chunks" => {
                        if segments.len() != 8 {
                            return Err(FormatError::InvalidObjectKey {
                                raw: raw.to_string(),
                                reason: "expected chunks/<kind>/sha256-<hex>.json",
                            });
                        }
                        let kind = ChunkKind::parse_path_segment(segments[6]).ok_or_else(|| {
                            FormatError::InvalidObjectKey {
                                raw: raw.to_string(),
                                reason: "unknown chunk kind segment",
                            }
                        })?;
                        let Some(digest_seg) = segments[7].strip_suffix(".json") else {
                            return Err(FormatError::InvalidObjectKey {
                                raw: raw.to_string(),
                                reason: "chunk key must end with .json",
                            });
                        };
                        let digest = Sha256Digest::parse_path_segment(digest_seg)?;
                        Ok(Self::Chunk {
                            library_id,
                            writer_id,
                            kind,
                            digest,
                        })
                    }
                    _ => Err(FormatError::InvalidObjectKey {
                        raw: raw.to_string(),
                        reason: "expected manifests or chunks under writers/<writer-id>/",
                    }),
                }
            }
            _ => Err(FormatError::InvalidObjectKey {
                raw: raw.to_string(),
                reason: "expected blobs, migrations, or writers under v2/libraries/<library-id>/",
            }),
        }
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}
