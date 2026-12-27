//! Consistent local SQLite/file inventory and read-only legacy source
//! inventory (#370 M5a).
//!
//! Captures WAL-consistent SQLite snapshots without writing to the active
//! database, replays retired snapshots and event logs inside a disposable
//! in-memory SQLite database, verifies actual book/cover bytes and SHA-256
//! digests, validates entity IDs/formats/links/ownership, and keeps every
//! unavailable, evicted, malformed, or truncated input explicitly unresolved.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use base64::Engine as _;
use flate2::read::ZlibDecoder;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

static PDFIUM_VALIDATE_LOCK: Mutex<()> = Mutex::new(());

use crate::db::Db;
use crate::sync::blob::{
    book_media_type, content_ref_from_bytes, content_ref_from_file, cover_ref_from_bytes,
    detect_image_media_type,
};
use crate::sync::capture::{list_dirty_revisions_on, load_replica_state_on, DirtyRevision};
use crate::sync::format::{
    check_blob_payload_allowed, validate_entity_id, LibraryId, ObjectKey, Sha256Digest,
};
use crate::sync::identity::{load_local_state_opt_on, CaptureState, LocalSyncState};
use crate::sync::merge::{BookFormat, ContentRef, ReadingPosition, ReadingStatus, ReplicaState};
use crate::sync::publish::{load_active_destination, DestinationRecord};
use crate::sync::reconcile::{canonical_rel_path_key, is_safe_book_rel_path};

use super::baseline::{
    canonical_reading_position_value, canonical_vocab_schedule_value,
    compute_observed_legacy_state_hash,
};
use super::legacy_source::{
    hash_legacy_device_id, is_safe_cover_rel_path, read_existing_device_identity, LegacyBookRow,
    LegacyEvent, LegacyEventBody, LegacySnapshot, LegacySource, SourceFileAvailability,
    SourceReadOutcome, LEGACY_EVENT_SCHEMA_VERSION, LEGACY_SNAPSHOT_SCHEMA_VERSION,
};
use super::{
    ensure_recovery_schema_ready_on, RecoveryDiagnostic, RecoveryError, RecoveryResult,
    UnresolvedItem,
};

pub const PRE_SYNC_DEVICE_SENTINEL: &str = "migration";

/// Privacy-safe per-writer legacy snapshot and log coverage recorded in a
/// `MigrationBaseline` and inspected when detecting subsequent legacy writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyWriterCoverage {
    /// Canonical `sha256:<64-hex>` hash of the legacy device identifier.
    pub device_id_hash: String,
    pub snapshot_id: Option<String>,
    pub snapshot_generated_at: Option<i64>,
    pub snapshot_digest: Option<String>,
    pub min_event_id: Option<String>,
    pub max_event_id: Option<String>,
    pub max_event_ts: Option<i64>,
    pub event_count: u64,
    pub log_digest: Option<String>,
}

/// Verified or unavailable state of one book or cover binary asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedAssetState {
    Verified {
        content_ref: ContentRef,
        /// Safe relative path inside `books/` or `covers/` (local-only, never
        /// exported to portable artifacts).
        rel_path: Option<String>,
        /// Optional in-memory bytes for small covers (e.g. `books.cover_data`
        /// or snapshot base64 covers).
        inline_bytes: Option<Vec<u8>>,
    },
    EvictedPlaceholder {
        rel_path: Option<String>,
    },
    Missing {
        rel_path: Option<String>,
    },
    Unavailable {
        rel_path: Option<String>,
        reason: String,
    },
    Invalid {
        rel_path: Option<String>,
        reason: String,
    },
}

impl VerifiedAssetState {
    pub fn content_ref(&self) -> Option<&ContentRef> {
        match self {
            Self::Verified { content_ref, .. } => Some(content_ref),
            _ => None,
        }
    }
}

/// Consistent materialized row snapshot for one book (local SQLite or replayed
/// legacy source).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedBook {
    pub id: String,
    pub title: String,
    pub author: String,
    pub description: Option<String>,
    pub cover_path: Option<String>,
    pub file_path: String,
    pub format_raw: String,
    pub format: Option<BookFormat>,
    pub genre: Option<String>,
    pub status_raw: String,
    pub progress: i32,
    pub current_cfi: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
    pub file_asset: VerifiedAssetState,
    pub cover_asset: Option<VerifiedAssetState>,
}

impl MaterializedBook {
    pub fn normalized_reading_position(&self) -> RecoveryResult<ReadingPosition> {
        let status = match self.status_raw.as_str() {
            "unread" => ReadingStatus::Unread,
            "reading" => ReadingStatus::Reading,
            "finished" => ReadingStatus::Finished,
            other => {
                return Err(RecoveryError::CorruptState(format!(
                    "book {} has unsupported reading status {other:?}",
                    self.id
                )))
            }
        };
        let progress_u8 = if status == ReadingStatus::Finished {
            100
        } else {
            self.progress.clamp(0, 100) as u8
        };
        ReadingPosition::new(status, progress_u8, self.current_cfi.clone())
            .map_err(|e| RecoveryError::CorruptState(format!("book {} reading state: {e}", self.id)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedHighlight {
    pub id: String,
    pub book_id: String,
    pub cfi_range: String,
    pub color: String,
    pub note: Option<String>,
    pub text_content: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedBookmark {
    pub id: String,
    pub book_id: String,
    pub cfi: String,
    pub label: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedVocab {
    pub id: String,
    pub book_id: String,
    pub word: String,
    pub definition: String,
    pub context_sentence: Option<String>,
    pub context_explanation: Option<String>,
    pub cfi: Option<String>,
    pub mastery: String,
    pub review_count: i64,
    pub next_review_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedCollection {
    pub id: String,
    pub name: String,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedMembership {
    pub collection_id: String,
    pub book_id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedChat {
    pub id: String,
    pub book_id: String,
    pub title: String,
    pub model: Option<String>,
    pub pinned: bool,
    pub metadata: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedChatMessage {
    pub id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub context: Option<String>,
    pub metadata: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct MaterializedLibrary {
    pub books: BTreeMap<String, MaterializedBook>,
    pub highlights: BTreeMap<String, MaterializedHighlight>,
    pub bookmarks: BTreeMap<String, MaterializedBookmark>,
    pub vocab_words: BTreeMap<String, MaterializedVocab>,
    pub collections: BTreeMap<String, MaterializedCollection>,
    pub memberships: BTreeMap<(String, String), MaterializedMembership>,
    pub chats: BTreeMap<String, MaterializedChat>,
    pub chat_messages: BTreeMap<String, MaterializedChatMessage>,
    /// `entity_tag -> (entity_id -> max_ts)`.
    pub tombstones: BTreeMap<String, BTreeMap<String, i64>>,
    /// Sorted canonical SHA-256 digests of per-entity/field legacy states
    /// actually observed during snapshot/event/legacy-DB replay.
    pub observed_legacy_states: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocalPendingEvent {
    pub outbox_id: String,
    pub ts: i64,
    pub created_at: i64,
    pub body: LegacyEventBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalReplayCursor {
    pub peer_device_hash: String,
    pub last_event_id: Option<String>,
    pub last_snapshot_id: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpNotifyMarker {
    pub mtime_ms: i64,
    pub byte_length: u64,
    pub digest: Sha256Digest,
}

/// Complete read-only inventory of the active local library (`quill.db` +
/// verified local `books/` and covers).
#[derive(Debug, Clone)]
pub struct LocalInventory {
    pub library: MaterializedLibrary,
    pub local_device_uuid: Option<String>,
    pub local_device_id_hash: Option<String>,
    pub replay_cursors: Vec<LocalReplayCursor>,
    pub pending_events: Vec<LocalPendingEvent>,
    pub local_sync_state: Option<LocalSyncState>,
    pub replica_state: ReplicaState,
    pub dirty_revisions: Vec<DirtyRevision>,
    pub active_destination: Option<DestinationRecord>,
    pub stored_baseline_ids: BTreeMap<String, BTreeSet<String>>,
    pub mcp_notify: Option<McpNotifyMarker>,
    /// Canonical lowercase relative paths (`books/<name>`) of all non-hidden
    /// files currently occupying `data_dir/books/` (including orphans).
    pub disk_book_paths: BTreeSet<String>,
    pub unresolved: Vec<UnresolvedItem>,
    pub diagnostics: Vec<RecoveryDiagnostic>,
    /// Deterministic SHA-256 over all synced rows, legacy rows, and sync tables
    /// in SQLite. Recomputed inside `BEGIN IMMEDIATE` at commit to catch
    /// concurrent desktop or standalone MCP writes.
    pub db_fingerprint: Sha256Digest,
    /// Deterministic SHA-256 over local file existence/digests + `.mcp-notify`.
    pub files_fingerprint: Sha256Digest,
}

impl LocalInventory {
    pub fn has_legacy_evidence(&self) -> bool {
        !self.replay_cursors.is_empty()
            || !self.library.tombstones.is_empty()
            || !self.pending_events.is_empty()
            || self.library.books.values().any(|b| {
                b.updated_by_device != PRE_SYNC_DEVICE_SENTINEL
                    || matches!(b.file_asset, VerifiedAssetState::Missing { .. })
            })
            || self
                .library
                .highlights
                .values()
                .any(|h| h.updated_by_device != PRE_SYNC_DEVICE_SENTINEL)
            || self
                .library
                .vocab_words
                .values()
                .any(|v| v.updated_by_device != PRE_SYNC_DEVICE_SENTINEL)
            || self
                .library
                .collections
                .values()
                .any(|c| c.updated_by_device != PRE_SYNC_DEVICE_SENTINEL)
            || self
                .library
                .chats
                .values()
                .any(|c| c.updated_by_device != PRE_SYNC_DEVICE_SENTINEL)
    }

    pub fn is_empty(&self) -> bool {
        self.library.books.is_empty()
            && self.library.highlights.is_empty()
            && self.library.bookmarks.is_empty()
            && self.library.vocab_words.is_empty()
            && self.library.collections.is_empty()
            && self.library.memberships.is_empty()
            && self.library.chats.is_empty()
            && self.library.chat_messages.is_empty()
            && self.library.tombstones.is_empty()
            && self.pending_events.is_empty()
    }
}

/// Complete read-only inventory of an injected legacy source (snapshots, logs,
/// tombstones, books, and covers).
#[derive(Debug, Clone)]
pub struct LegacySourceInventory {
    pub library: MaterializedLibrary,
    /// Keyed by canonical `sha256:<64-hex>` device ID hash.
    pub writer_coverage: BTreeMap<String, LegacyWriterCoverage>,
    pub unresolved: Vec<UnresolvedItem>,
    pub diagnostics: Vec<RecoveryDiagnostic>,
    /// Deterministic SHA-256 over every observed source object's availability
    /// and bytes so commit-time recheck detects any source drift.
    pub source_fingerprint: Sha256Digest,
    pub total_events_replayed: u64,
    pub total_snapshots_replayed: u64,
}

impl LegacySourceInventory {
    pub fn has_blocking_metadata_uncertainty(&self) -> bool {
        self.unresolved.iter().any(|u| {
            matches!(
                u,
                UnresolvedItem::IncompleteSourceListing { .. }
                    | UnresolvedItem::EvictedLegacyMetadata { .. }
                    | UnresolvedItem::UnavailableLegacyMetadata { .. }
                    | UnresolvedItem::MalformedLegacyMetadata { .. }
                    | UnresolvedItem::MalformedLegacyLogLine { .. }
                    | UnresolvedItem::MalformedLegacyEvent { .. }
            )
        })
    }
}

/// Verify that the active library root and its managed subdirectories (`books/`,
/// `covers/`, `.sync-recovery/`, `.sync-recovery/runs/`) are real non-symlink
/// directories so writes, rollbacks, and post-commit unlinks can never traverse
/// a symlink into a legacy source or unrelated folder.
pub(crate) fn validate_active_library_paths(data_dir: &Path) -> RecoveryResult<()> {
    let root_meta = fs::symlink_metadata(data_dir).map_err(|e| RecoveryError::InvalidActivePath {
        path: data_dir.display().to_string(),
        reason: format!("cannot stat active library root: {e}"),
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(RecoveryError::InvalidActivePath {
            path: data_dir.display().to_string(),
            reason: "active library root is a symlink or non-directory".to_string(),
        });
    }
    for rel in ["books", "covers", ".sync-recovery", ".sync-recovery/runs"] {
        let abs = data_dir.join(rel);
        match fs::symlink_metadata(&abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(RecoveryError::InvalidActivePath {
                        path: rel.to_string(),
                        reason: format!("active path {rel:?} is a symlink or non-directory"),
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(RecoveryError::InvalidActivePath {
                    path: rel.to_string(),
                    reason: format!("cannot inspect active path {rel:?}: {e}"),
                });
            }
        }
    }
    Ok(())
}

/// Verify that `data_dir` itself AND every existing path component along `rel`
/// (parents and leaf) is symlink-free before mutating or removing files.
pub(crate) fn ensure_no_symlink_components_under(data_dir: &Path, rel: &str) -> RecoveryResult<()> {
    validate_active_library_paths(data_dir)?;
    let mut cur = data_dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(RecoveryError::InvalidActivePath {
                                path: cur.display().to_string(),
                                reason: format!("path component under {rel:?} is a symlink"),
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => {
                        return Err(RecoveryError::InvalidActivePath {
                            path: cur.display().to_string(),
                            reason: format!("cannot inspect path component under {rel:?}: {e}"),
                        });
                    }
                }
            }
            _ => {
                return Err(RecoveryError::InvalidActivePath {
                    path: rel.to_string(),
                    reason: "relative path contains disallowed non-normal component".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Hash EVERY non-internal table in SQLite (`sqlite_master` driven) so
/// rollback staleness detection catches edits to ANY table overwritten by a
/// whole-database restore (`settings`, `translations`, `books`, `highlights`,
/// all `sync_*` tables, etc.). Optionally skips the single `sync_recovery_runs`
/// row identified by `exclude_run_id` so this run's own phase transitions do
/// not look like external edits while all other runs remain guarded.
pub(crate) fn compute_rollback_guard_db_fingerprint_on(
    conn: &Connection,
    exclude_run_id: Option<&str>,
) -> RecoveryResult<Sha256Digest> {
    compute_dynamic_db_fingerprint_on(conn, exclude_run_id, false)
}

/// Hash EVERY non-internal, non-`sync_%` table in SQLite (`settings`,
/// `translations`, `books`, `highlights`, `bookmarks`, `vocab_words`,
/// `collections`, `collection_books`, `chats`, `chat_messages`,
/// `book_settings`, `_tombstones`, `_pending_publish`, `_replay_state`, etc.)
/// so publish/resume fingerprint refreshes can NEVER silently absorb concurrent
/// user/settings/MCP edits into rollback guards.
pub(crate) fn compute_non_sync_db_fingerprint_on(
    conn: &Connection,
) -> RecoveryResult<Sha256Digest> {
    compute_dynamic_db_fingerprint_on(conn, None, true)
}

fn compute_dynamic_db_fingerprint_on(
    conn: &Connection,
    exclude_run_id: Option<&str>,
    exclude_sync_tables: bool,
) -> RecoveryResult<Sha256Digest> {
    let mut hasher = Sha256::new();
    let table_names: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    for table in table_names {
        if exclude_sync_tables && table.starts_with("sync_") {
            continue;
        }
        let escaped_table = table.replace('"', "\"\"");
        let cols: Vec<String> = {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{escaped_table}\")"))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        if cols.is_empty() {
            continue;
        }
        hasher.update(b"TABLE:");
        hasher.update(table.as_bytes());
        hasher.update(b"\x00");

        let select_cols: Vec<String> = cols
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect();
        let order_cols = select_cols.join(", ");
        let sql = if table == "sync_recovery_runs" && exclude_run_id.is_some() {
            format!(
                "SELECT {} FROM \"{escaped_table}\" WHERE run_id != ?1 ORDER BY {order_cols}",
                select_cols.join(", ")
            )
        } else {
            format!(
                "SELECT {} FROM \"{escaped_table}\" ORDER BY {order_cols}",
                select_cols.join(", ")
            )
        };

        let mut stmt = conn.prepare(&sql)?;
        let col_count = stmt.column_count();
        let mut rows = if table == "sync_recovery_runs" {
            if let Some(excl) = exclude_run_id {
                stmt.query(params![excl])?
            } else {
                stmt.query([])?
            }
        } else {
            stmt.query([])?
        };
        while let Some(row) = rows.next()? {
            hasher.update(b"R");
            for idx in 0..col_count {
                match row.get_ref(idx)? {
                    rusqlite::types::ValueRef::Null => hasher.update(b"N;"),
                    rusqlite::types::ValueRef::Integer(i) => {
                        hasher.update(b"I");
                        hasher.update(i.to_be_bytes());
                    }
                    rusqlite::types::ValueRef::Real(f) => {
                        hasher.update(b"F");
                        hasher.update(f.to_bits().to_be_bytes());
                    }
                    rusqlite::types::ValueRef::Text(s) => {
                        hasher.update(b"T");
                        hasher.update((s.len() as u64).to_be_bytes());
                        hasher.update(s);
                    }
                    rusqlite::types::ValueRef::Blob(b) => {
                        hasher.update(b"B");
                        hasher.update((b.len() as u64).to_be_bytes());
                        hasher.update(b);
                    }
                }
            }
        }
    }

    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?)
}

/// Compute a deterministic SHA-256 fingerprint of all synced entity rows,
/// legacy tables (`_tombstones`, `_pending_publish`, `_replay_state`), and
/// M3a/M3b/M5a state inside an active SQLite transaction.
///
/// Called both during read-only preview inventory and inside the `BEGIN IMMEDIATE`
/// commit transaction so any concurrent desktop or standalone MCP edit between
/// preview and commit is caught atomically.
pub(crate) fn compute_local_db_fingerprint_on(tx: &Transaction<'_>) -> RecoveryResult<Sha256Digest> {
    let mut hasher = Sha256::new();
    let queries = [
        (
            "books",
            "SELECT id, title, author, description, cover_path, file_path, format, genre,
                    status, progress, current_cfi, created_at, updated_at, updated_by_device,
                    LENGTH(cover_data), COALESCE(HEX(cover_data), '')
             FROM books ORDER BY id ASC",
        ),
        (
            "highlights",
            "SELECT id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device
             FROM highlights ORDER BY id ASC",
        ),
        (
            "bookmarks",
            "SELECT id, book_id, cfi, label, created_at, updated_at
             FROM bookmarks ORDER BY id ASC",
        ),
        (
            "vocab_words",
            "SELECT id, book_id, word, definition, context_sentence, context_explanation, cfi,
                    mastery, review_count, next_review_at, created_at, updated_at, updated_by_device
             FROM vocab_words ORDER BY id ASC",
        ),
        (
            "collections",
            "SELECT id, name, sort_order, created_at, updated_at, updated_by_device
             FROM collections ORDER BY id ASC",
        ),
        (
            "collection_books",
            "SELECT collection_id, book_id, created_at, updated_at, updated_by_device
             FROM collection_books ORDER BY collection_id ASC, book_id ASC",
        ),
        (
            "chats",
            "SELECT id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device
             FROM chats ORDER BY id ASC",
        ),
        (
            "chat_messages",
            "SELECT id, chat_id, role, content, context, metadata, created_at, updated_at
             FROM chat_messages ORDER BY id ASC",
        ),
        (
            "_tombstones",
            "SELECT entity, id, ts FROM _tombstones ORDER BY entity ASC, id ASC",
        ),
        (
            "_pending_publish",
            "SELECT id, ts, body_json, created_at FROM _pending_publish ORDER BY created_at ASC, id ASC",
        ),
        (
            "_replay_state",
            "SELECT peer_device, last_event_id, last_snapshot_id, updated_at
             FROM _replay_state ORDER BY peer_device ASC",
        ),
        (
            "sync_local_state",
            "SELECT writer_id, counter, revision_seq, install_token, capture_state, writer_generation
             FROM sync_local_state WHERE id = 1",
        ),
        (
            "sync_books",
            "SELECT id, record_json, is_deleted FROM sync_books ORDER BY id ASC",
        ),
        (
            "sync_reading_states",
            "SELECT book_id, record_json FROM sync_reading_states ORDER BY book_id ASC",
        ),
        (
            "sync_highlights",
            "SELECT id, book_id, record_json FROM sync_highlights ORDER BY id ASC",
        ),
        (
            "sync_bookmarks",
            "SELECT id, book_id, record_json FROM sync_bookmarks ORDER BY id ASC",
        ),
        (
            "sync_vocab_words",
            "SELECT id, book_id, record_json FROM sync_vocab_words ORDER BY id ASC",
        ),
        (
            "sync_collections",
            "SELECT id, record_json FROM sync_collections ORDER BY id ASC",
        ),
        (
            "sync_collection_memberships",
            "SELECT collection_id, book_id, record_json
             FROM sync_collection_memberships ORDER BY collection_id ASC, book_id ASC",
        ),
        (
            "sync_chats",
            "SELECT id, book_id, record_json FROM sync_chats ORDER BY id ASC",
        ),
        (
            "sync_chat_messages",
            "SELECT id, chat_id, msg_order, record_json
             FROM sync_chat_messages ORDER BY id ASC",
        ),
        (
            "sync_dirty_revisions",
            "SELECT domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                    base_supersedes_json, unpublished_review_delta
             FROM sync_dirty_revisions
             ORDER BY domain ASC, entity_id ASC, secondary_id ASC, field ASC",
        ),
        (
            "sync_destinations",
            "SELECT provider, account_id, library_id, binding_epoch, status, is_active,
                    protection_mode, pause_reason, last_synced_state_digest
             FROM sync_destinations
             ORDER BY provider ASC, account_id ASC, library_id ASC",
        ),
        (
            "sync_destination_writers",
            "SELECT provider, account_id, library_id, writer_id, last_allocated_generation,
                    last_confirmed_generation, last_confirmed_manifest_digest
             FROM sync_destination_writers
             ORDER BY provider ASC, account_id ASC, library_id ASC, writer_id ASC",
        ),
        (
            "sync_staged_generations",
            "SELECT provider, account_id, library_id, binding_epoch, writer_id, generation,
                    manifest_digest, state_fingerprint, status
             FROM sync_staged_generations
             ORDER BY provider ASC, account_id ASC, library_id ASC",
        ),
        (
            "sync_staged_objects",
            "SELECT provider, account_id, library_id, object_key, object_kind, digest,
                    byte_length, upload_state
             FROM sync_staged_objects
             ORDER BY provider ASC, account_id ASC, library_id ASC, object_key ASC",
        ),
        (
            "sync_writer_receive_state",
            "SELECT provider, account_id, library_id, writer_id, last_applied_generation,
                    last_applied_manifest_digest, highest_seen_generation, pending_incomplete_generation
             FROM sync_writer_receive_state
             ORDER BY provider ASC, account_id ASC, library_id ASC, writer_id ASC",
        ),
        (
            "sync_download_queue",
            "SELECT provider, account_id, library_id, book_id, asset_kind, digest, status
             FROM sync_download_queue
             ORDER BY provider ASC, account_id ASC, library_id ASC, book_id ASC, asset_kind ASC",
        ),
        (
            "sync_reconcile_state",
            "SELECT provider, account_id, library_id, last_verified_sync_at, last_pruned_generation, last_error
             FROM sync_reconcile_state
             ORDER BY provider ASC, account_id ASC, library_id ASC",
        ),
        (
            "sync_recovery_runs",
            "SELECT run_id, scenario, phase, provider, account_id, library_id, baseline_id
             FROM sync_recovery_runs
             ORDER BY run_id ASC",
        ),
        (
            "sync_migration_baselines",
            "SELECT library_id, baseline_id, baseline_state_digest, origin_kind
             FROM sync_migration_baselines
             ORDER BY library_id ASC, baseline_id ASC",
        ),
    ];

    for (tag, sql) in queries {
        hasher.update(tag.as_bytes());
        hasher.update(b"\x00");
        let mut stmt = tx.prepare(sql)?;
        let col_count = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            hasher.update(b"R");
            for idx in 0..col_count {
                match row.get_ref(idx)? {
                    rusqlite::types::ValueRef::Null => hasher.update(b"N;"),
                    rusqlite::types::ValueRef::Integer(i) => {
                        hasher.update(b"I");
                        hasher.update(i.to_be_bytes());
                    }
                    rusqlite::types::ValueRef::Real(f) => {
                        hasher.update(b"F");
                        hasher.update(f.to_bits().to_be_bytes());
                    }
                    rusqlite::types::ValueRef::Text(s) => {
                        hasher.update(b"T");
                        hasher.update((s.len() as u64).to_be_bytes());
                        hasher.update(s);
                    }
                    rusqlite::types::ValueRef::Blob(b) => {
                        hasher.update(b"B");
                        hasher.update((b.len() as u64).to_be_bytes());
                        hasher.update(b);
                    }
                }
            }
        }
    }

    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?)
}

fn inspect_mcp_notify_marker(data_dir: &Path) -> Option<McpNotifyMarker> {
    let path = data_dir.join(".mcp-notify");
    let meta = fs::metadata(&path).ok()?;
    let bytes = fs::read(&path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some(McpNotifyMarker {
        mtime_ms,
        byte_length: bytes.len() as u64,
        digest: Sha256Digest::from_bytes(&bytes),
    })
}

/// Capture a consistent read-only inventory of the active local library
/// (`quill.db` via a single WAL-consistent read transaction, plus verified
/// local book/cover files hashed outside the SQLite lock).
pub fn inventory_local_library(db: &Db) -> RecoveryResult<LocalInventory> {
    validate_active_library_paths(&db.data_dir)?;
    let local_device_uuid =
        read_existing_device_identity(&db.data_dir).map(|d| d.device_uuid);
    let local_device_id_hash = local_device_uuid
        .as_deref()
        .map(|u| hash_legacy_device_id(u).as_prefixed_str());
    let mcp_notify = inspect_mcp_notify_marker(&db.data_dir);

    struct RawLocalBook {
        id: String,
        title: String,
        author: String,
        description: Option<String>,
        cover_path: Option<String>,
        file_path: String,
        format_raw: String,
        genre: Option<String>,
        status_raw: String,
        progress: i32,
        current_cfi: Option<String>,
        created_at: i64,
        updated_at: i64,
        updated_by_device: String,
        cover_data: Option<Vec<u8>>,
    }

    let mut unresolved = Vec::new();
    let mut diagnostics = Vec::new();

    let (
        raw_books,
        mut library,
        replay_cursors,
        raw_pending,
        local_sync_state,
        replica_state,
        dirty_revisions,
        stored_baseline_ids,
        db_fingerprint,
    ) = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        ensure_recovery_schema_ready_on(&tx)?;

        let db_fingerprint = compute_local_db_fingerprint_on(&tx)?;
        let local_sync_state = load_local_state_opt_on(&tx)?;
        let replica_state = if local_sync_state
            .as_ref()
            .is_some_and(|s| s.capture_state != CaptureState::Inactive)
        {
            load_replica_state_on(&tx)?
        } else {
            ReplicaState::new()
        };
        let dirty_revisions = list_dirty_revisions_on(&tx)?;

        let raw_books: Vec<RawLocalBook> = {
            let mut stmt = tx.prepare(
                "SELECT id, title, author, description, cover_path, file_path, format, genre,
                        status, progress, current_cfi, created_at, updated_at, updated_by_device,
                        cover_data
                 FROM books ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(RawLocalBook {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        author: r.get(2)?,
                        description: r.get(3)?,
                        cover_path: r.get(4)?,
                        file_path: r.get(5)?,
                        format_raw: r.get(6)?,
                        genre: r.get(7)?,
                        status_raw: r.get(8)?,
                        progress: r.get(9)?,
                        current_cfi: r.get(10)?,
                        created_at: r.get(11)?,
                        updated_at: r.get(12)?,
                        updated_by_device: r.get(13)?,
                        cover_data: r.get(14)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        let mut lib = MaterializedLibrary::default();
        read_non_book_tables_on(&tx, &mut lib)?;

        let replay_cursors: Vec<LocalReplayCursor> = {
            let mut stmt = tx.prepare(
                "SELECT peer_device, last_event_id, last_snapshot_id, updated_at
                 FROM _replay_state ORDER BY peer_device ASC",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let peer: String = r.get(0)?;
                    Ok(LocalReplayCursor {
                        peer_device_hash: hash_legacy_device_id(&peer).as_prefixed_str(),
                        last_event_id: r.get(1)?,
                        last_snapshot_id: r.get(2)?,
                        updated_at: r.get(3)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        let raw_pending: Vec<(String, i64, String, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT id, ts, body_json, created_at
                 FROM _pending_publish ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        let mut stored_baselines: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT library_id, baseline_id FROM sync_migration_baselines
                 ORDER BY library_id ASC, baseline_id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            for (lib_id, b_id) in rows {
                stored_baselines.entry(lib_id).or_default().insert(b_id);
            }
        }

        tx.commit()?;
        (
            raw_books,
            lib,
            replay_cursors,
            raw_pending,
            local_sync_state,
            replica_state,
            dirty_revisions,
            stored_baselines,
            db_fingerprint,
        )
    };

    let active_destination = load_active_destination(db)?;

    // Parse `_pending_publish` rows strictly.
    let mut pending_events = Vec::new();
    for (outbox_id, ts, body_json, created_at) in raw_pending {
        match serde_json::from_str::<LegacyEventBody>(&body_json) {
            Ok(body) => pending_events.push(LocalPendingEvent {
                outbox_id,
                ts,
                created_at,
                body,
            }),
            Err(err) => {
                unresolved.push(UnresolvedItem::MalformedPendingEvent {
                    outbox_id,
                    detail: err.to_string(),
                });
            }
        }
    }

    // Verify local book files and covers OUTSIDE any SQLite write lock.
    let mut files_hasher = Sha256::new();
    // Hash device identity & local sync config files into `files_fingerprint`
    // so device.json / .sync-install-token / .icloud_setting changes invalidate
    // stale previews immediately.
    for meta_rel in [
        "device.json",
        crate::sync::identity::INSTALL_TOKEN_FILE,
        super::LEGACY_SETTINGS_FILE,
    ] {
        files_hasher.update(b"meta:");
        files_hasher.update(meta_rel.as_bytes());
        let abs = db.data_dir.join(meta_rel);
        match fs::read(&abs) {
            Ok(b) => {
                files_hasher.update(b":B:");
                files_hasher.update(Sha256Digest::from_bytes(&b).as_bytes());
            }
            Err(_) => files_hasher.update(b":M"),
        }
    }
    if let Some(ref marker) = mcp_notify {
        files_hasher.update(b"mcp:");
        files_hasher.update(marker.mtime_ms.to_be_bytes());
        files_hasher.update(marker.byte_length.to_be_bytes());
        files_hasher.update(marker.digest.as_bytes());
    }

    // Inventory all current non-hidden occupants on disk under `data_dir/books/`
    // (including orphans) for no-clobber path allocation & freshness tracking.
    let mut disk_book_paths = BTreeSet::new();
    let books_dir = db.data_dir.join("books");
    if let Ok(rd) = fs::read_dir(&books_dir) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    None
                } else {
                    Some(name)
                }
            })
            .collect();
        names.sort();
        for name in names {
            let rel = format!("books/{name}");
            let key = canonical_rel_path_key(&rel);
            disk_book_paths.insert(key);
            files_hasher.update(b"disk:");
            files_hasher.update(rel.as_bytes());
            if let Ok(meta) = fs::symlink_metadata(books_dir.join(&name)) {
                files_hasher.update(meta.len().to_be_bytes());
            }
        }
    }

    for rb in raw_books {
        let format = parse_strict_book_format(&rb.format_raw);
        if format.is_none() {
            diagnostics.push(RecoveryDiagnostic::UnsupportedBookFormat {
                book_id: rb.id.clone(),
                format: rb.format_raw.clone(),
            });
        }

        let file_asset = verify_local_book_file(&db.data_dir, &rb.file_path, format);
        let cover_asset = verify_local_cover_asset(
            &db.data_dir,
            rb.cover_data.as_deref(),
            rb.cover_path.as_deref(),
        );

        files_hasher.update(rb.id.as_bytes());
        files_hasher.update(b":");
        hash_asset_state(&mut files_hasher, &file_asset);
        if let Some(ref cov) = cover_asset {
            files_hasher.update(b"C");
            hash_asset_state(&mut files_hasher, cov);
        }

        library.books.insert(
            rb.id.clone(),
            MaterializedBook {
                id: rb.id,
                title: rb.title,
                author: rb.author,
                description: rb.description,
                cover_path: rb.cover_path,
                file_path: rb.file_path,
                format_raw: rb.format_raw,
                format,
                genre: rb.genre,
                status_raw: rb.status_raw,
                progress: rb.progress,
                current_cfi: rb.current_cfi,
                created_at: rb.created_at,
                updated_at: rb.updated_at,
                updated_by_device: rb.updated_by_device,
                file_asset,
                cover_asset,
            },
        );
    }

    validate_materialized_library_ids_and_links(&library, "local", &mut diagnostics, &mut unresolved);

    let files_digest = files_hasher.finalize();
    let files_hex: String = files_digest.iter().map(|b| format!("{b:02x}")).collect();
    let files_fingerprint = Sha256Digest::parse_canonical(&format!("sha256:{files_hex}"))?;

    Ok(LocalInventory {
        library,
        local_device_uuid,
        local_device_id_hash,
        replay_cursors,
        pending_events,
        local_sync_state,
        replica_state,
        dirty_revisions,
        active_destination,
        stored_baseline_ids,
        mcp_notify,
        disk_book_paths,
        unresolved,
        diagnostics,
        db_fingerprint,
        files_fingerprint,
    })
}

fn read_non_book_tables_on(
    conn: &Connection,
    lib: &mut MaterializedLibrary,
) -> RecoveryResult<()> {
    {
        let mut stmt = conn.prepare(
            "SELECT id, book_id, cfi_range, color, note, text_content,
                    created_at, updated_at, updated_by_device
             FROM highlights ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedHighlight {
                    id: r.get(0)?,
                    book_id: r.get(1)?,
                    cfi_range: r.get(2)?,
                    color: r.get(3)?,
                    note: r.get(4)?,
                    text_content: r.get(5)?,
                    created_at: r.get(6)?,
                    updated_at: r.get(7)?,
                    updated_by_device: r.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.highlights.insert(row.id.clone(), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT id, book_id, cfi, label, created_at, updated_at
             FROM bookmarks ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedBookmark {
                    id: r.get(0)?,
                    book_id: r.get(1)?,
                    cfi: r.get(2)?,
                    label: r.get(3)?,
                    created_at: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.bookmarks.insert(row.id.clone(), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT id, book_id, word, definition, context_sentence, context_explanation,
                    cfi, mastery, review_count, next_review_at,
                    created_at, updated_at, updated_by_device
             FROM vocab_words ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedVocab {
                    id: r.get(0)?,
                    book_id: r.get(1)?,
                    word: r.get(2)?,
                    definition: r.get(3)?,
                    context_sentence: r.get(4)?,
                    context_explanation: r.get(5)?,
                    cfi: r.get(6)?,
                    mastery: r.get(7)?,
                    review_count: r.get(8)?,
                    next_review_at: r.get(9)?,
                    created_at: r.get(10)?,
                    updated_at: r.get(11)?,
                    updated_by_device: r.get(12)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.vocab_words.insert(row.id.clone(), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT id, name, sort_order, created_at, updated_at, updated_by_device
             FROM collections ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedCollection {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    sort_order: r.get(2)?,
                    created_at: r.get(3)?,
                    updated_at: r.get(4)?,
                    updated_by_device: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.collections.insert(row.id.clone(), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT collection_id, book_id, created_at, updated_at, updated_by_device
             FROM collection_books ORDER BY collection_id ASC, book_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedMembership {
                    collection_id: r.get(0)?,
                    book_id: r.get(1)?,
                    created_at: r.get(2)?,
                    updated_at: r.get(3)?,
                    updated_by_device: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.memberships
                .insert((row.collection_id.clone(), row.book_id.clone()), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device
             FROM chats ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedChat {
                    id: r.get(0)?,
                    book_id: r.get(1)?,
                    title: r.get(2)?,
                    model: r.get(3)?,
                    pinned: r.get::<_, i64>(4)? != 0,
                    metadata: r.get(5)?,
                    created_at: r.get(6)?,
                    updated_at: r.get(7)?,
                    updated_by_device: r.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.chats.insert(row.id.clone(), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, role, content, context, metadata, created_at, updated_at
             FROM chat_messages ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MaterializedChatMessage {
                    id: r.get(0)?,
                    chat_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    context: r.get(4)?,
                    metadata: r.get(5)?,
                    created_at: r.get(6)?,
                    updated_at: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            lib.chat_messages.insert(row.id.clone(), row);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT entity, id, ts FROM _tombstones ORDER BY entity ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (entity, id, ts) in rows {
            let entry = lib
                .tombstones
                .entry(entity)
                .or_default()
                .entry(id)
                .or_insert(ts);
            if ts > *entry {
                *entry = ts;
            }
        }
    }

    Ok(())
}

pub(crate) fn parse_strict_book_format(raw: &str) -> Option<BookFormat> {
    if raw.eq_ignore_ascii_case("epub") {
        Some(BookFormat::Epub)
    } else if raw.eq_ignore_ascii_case("pdf") {
        Some(BookFormat::Pdf)
    } else {
        None
    }
}

fn verify_local_book_file(
    data_dir: &Path,
    file_path: &str,
    format: Option<BookFormat>,
) -> VerifiedAssetState {
    if !is_safe_book_rel_path(file_path) {
        return VerifiedAssetState::Invalid {
            rel_path: Some(file_path.to_string()),
            reason: "unsafe or non-relative book file_path".to_string(),
        };
    }
    let abs = data_dir.join(file_path);
    match fs::symlink_metadata(&abs) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return VerifiedAssetState::Invalid {
                    rel_path: Some(file_path.to_string()),
                    reason: "book path is a symlink or non-regular file".to_string(),
                };
            }
            if meta.len() == 0 {
                return VerifiedAssetState::Invalid {
                    rel_path: Some(file_path.to_string()),
                    reason: "book file is empty".to_string(),
                };
            }
            let Some(fmt) = format else {
                return VerifiedAssetState::Invalid {
                    rel_path: Some(file_path.to_string()),
                    reason: "unsupported book format".to_string(),
                };
            };
            if let Err(reason) = verify_non_database_file_header(&abs) {
                return VerifiedAssetState::Invalid {
                    rel_path: Some(file_path.to_string()),
                    reason,
                };
            }
            if let Err(reason) = verify_readable_book_file(&abs, fmt) {
                return VerifiedAssetState::Invalid {
                    rel_path: Some(file_path.to_string()),
                    reason,
                };
            }
            match content_ref_from_file(&abs, book_media_type(fmt)) {
                Ok(content_ref) => VerifiedAssetState::Verified {
                    content_ref,
                    rel_path: Some(file_path.to_string()),
                    inline_bytes: None,
                },
                Err(e) => VerifiedAssetState::Unavailable {
                    rel_path: Some(file_path.to_string()),
                    reason: e.to_string(),
                },
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => VerifiedAssetState::Missing {
            rel_path: Some(file_path.to_string()),
        },
        Err(e) => VerifiedAssetState::Unavailable {
            rel_path: Some(file_path.to_string()),
            reason: e.to_string(),
        },
    }
}

fn verify_local_cover_asset(
    data_dir: &Path,
    cover_data: Option<&[u8]>,
    cover_path: Option<&str>,
) -> Option<VerifiedAssetState> {
    if let Some(bytes) = cover_data {
        if !bytes.is_empty() {
            return Some(verify_inline_cover_bytes(bytes, None));
        }
    }
    let path = cover_path.filter(|p| !p.is_empty() && *p != "none")?;
    if !is_safe_cover_rel_path(path) {
        return Some(VerifiedAssetState::Invalid {
            rel_path: Some(path.to_string()),
            reason: "unsafe or non-relative cover_path".to_string(),
        });
    }
    let abs = data_dir.join(path);
    match fs::symlink_metadata(&abs) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
                return Some(VerifiedAssetState::Invalid {
                    rel_path: Some(path.to_string()),
                    reason: "cover file is empty or non-regular".to_string(),
                });
            }
            match fs::read(&abs) {
                Ok(bytes) => Some(verify_inline_cover_bytes(&bytes, Some(path.to_string()))),
                Err(e) => Some(VerifiedAssetState::Unavailable {
                    rel_path: Some(path.to_string()),
                    reason: e.to_string(),
                }),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(VerifiedAssetState::Missing {
            rel_path: Some(path.to_string()),
        }),
        Err(e) => Some(VerifiedAssetState::Unavailable {
            rel_path: Some(path.to_string()),
            reason: e.to_string(),
        }),
    }
}

fn verify_inline_cover_bytes(bytes: &[u8], rel_path: Option<String>) -> VerifiedAssetState {
    if bytes.is_empty() {
        return VerifiedAssetState::Invalid {
            rel_path,
            reason: "cover payload is empty".to_string(),
        };
    }
    let digest = Sha256Digest::from_bytes(bytes);
    let sentinel = ObjectKey::blob(
        LibraryId::parse("verify").expect("static library id"),
        digest,
    );
    if let Err(err) = check_blob_payload_allowed(&sentinel, bytes) {
        return VerifiedAssetState::Invalid {
            rel_path,
            reason: err.to_string(),
        };
    }
    if let Err(reason) = verify_readable_cover_bytes(bytes) {
        return VerifiedAssetState::Invalid { rel_path, reason };
    }
    match cover_ref_from_bytes(Some(bytes)) {
        Ok(Some(content_ref)) => VerifiedAssetState::Verified {
            content_ref,
            rel_path,
            inline_bytes: Some(bytes.to_vec()),
        },
        Ok(None) => VerifiedAssetState::Invalid {
            rel_path,
            reason: "empty cover payload".to_string(),
        },
        Err(e) => VerifiedAssetState::Invalid {
            rel_path,
            reason: e.to_string(),
        },
    }
}

fn verify_non_database_file_header(path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut header = [0u8; 32];
    let n = file.read(&mut header).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("empty file".to_string());
    }
    let sentinel = ObjectKey::blob(
        LibraryId::parse("verify").expect("static library id"),
        Sha256Digest::from_bytes(&header[..n]),
    );
    check_blob_payload_allowed(&sentinel, &header[..n]).map_err(|e| e.to_string())
}

fn verify_readable_book_file(path: &Path, fmt: BookFormat) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read book file: {e}"))?;
    verify_readable_book_bytes(&bytes, fmt)
}

pub(crate) fn verify_readable_book_bytes(bytes: &[u8], fmt: BookFormat) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("book payload is empty".to_string());
    }
    match fmt {
        BookFormat::Epub => {
            let doc = epub::doc::EpubDoc::from_reader(Cursor::new(bytes))
                .map_err(|e| format!("EPUB failed real EpubDoc parse: {e}"))?;
            if doc.get_num_chapters() == 0 {
                return Err("EPUB contains zero readable chapters in spine".to_string());
            }
            Ok(())
        }
        BookFormat::Pdf => {
            if !bytes.starts_with(b"%PDF-") {
                return Err("PDF payload missing %PDF- header".to_string());
            }
            let _guard = PDFIUM_VALIDATE_LOCK.lock().ok();
            match crate::pdfium::pdfium() {
                Ok(pdfium) => {
                    match pdfium.load_pdf_from_byte_slice(bytes, None) {
                        Ok(doc) => {
                            if doc.pages().is_empty() {
                                return Err("PDF contains zero readable pages".to_string());
                            }
                            Ok(())
                        }
                        Err(e) => Err(format!("PDF failed real PDFium parse: {e}")),
                    }
                }
                Err(_) => verify_pdf_structural_fallback(bytes),
            }
        }
    }
}

fn verify_pdf_structural_fallback(bytes: &[u8]) -> Result<(), String> {
    let tail_start = bytes.len().saturating_sub(1024);
    let tail = String::from_utf8_lossy(&bytes[tail_start..]);
    if !tail.contains("%%EOF") {
        return Err("PDF payload missing %%EOF trailer".to_string());
    }
    let Some(pos) = tail.rfind("startxref") else {
        return Err("PDF payload missing startxref offset".to_string());
    };
    let after = &tail[pos + "startxref".len()..];
    let offset_str = after
        .split_whitespace()
        .next()
        .ok_or_else(|| "PDF startxref has no byte offset".to_string())?;
    let xref_offset: usize = offset_str
        .parse()
        .map_err(|_| format!("PDF startxref invalid offset {offset_str:?}"))?;
    if xref_offset >= bytes.len() {
        return Err("PDF startxref offset points past EOF".to_string());
    }
    let at_xref = &bytes[xref_offset..];
    let valid_xref = at_xref.starts_with(b"xref")
        || at_xref
            .iter()
            .take(32)
            .copied()
            .collect::<Vec<u8>>()
            .windows(4)
            .any(|w| w == b" obj");
    if !valid_xref {
        return Err("PDF startxref offset does not reference xref table or stream".to_string());
    }
    let has_catalog = bytes.windows(8).any(|w| w == b"/Catalog");
    let has_root = bytes.windows(5).any(|w| w == b"/Root");
    if !has_catalog || !has_root {
        return Err("PDF payload missing /Catalog or /Root".to_string());
    }
    Ok(())
}

fn png_crc32(data: &[u8]) -> u32 {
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

const MAX_COVER_DIMENSION: u32 = 16_384;
const MAX_COVER_DECODED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PNG_IDAT_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn verify_readable_cover_bytes(bytes: &[u8]) -> Result<(), String> {
    let mime = detect_image_media_type(bytes);
    match mime {
        "image/png" => {
            if bytes.len() < 33 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
                return Err("PNG cover header invalid or truncated".to_string());
            }
            let mut offset = 8usize;
            let mut ihdr: Option<(u32, u32, u8, u8)> = None;
            let mut idat_bytes = Vec::new();
            let mut saw_plte = false;
            let mut saw_iend = false;
            while offset + 12 <= bytes.len() {
                let len = u32::from_be_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3],
                ]) as usize;
                let chunk_type = &bytes[offset + 4..offset + 8];
                let data_start = offset + 8;
                let data_end = data_start
                    .checked_add(len)
                    .ok_or_else(|| "PNG chunk length overflow".to_string())?;
                let crc_end = data_end
                    .checked_add(4)
                    .ok_or_else(|| "PNG chunk CRC overflow".to_string())?;
                if crc_end > bytes.len() {
                    return Err("PNG cover truncated inside chunk".to_string());
                }
                let expected_crc = u32::from_be_bytes([
                    bytes[data_end],
                    bytes[data_end + 1],
                    bytes[data_end + 2],
                    bytes[data_end + 3],
                ]);
                let actual_crc = png_crc32(&bytes[offset + 4..data_end]);
                if actual_crc != expected_crc {
                    return Err("PNG chunk CRC32 mismatch".to_string());
                }
                let data = &bytes[data_start..data_end];
                if ihdr.is_none() {
                    if chunk_type != b"IHDR" || data.len() != 13 {
                        return Err("PNG cover first chunk is not a valid 13-byte IHDR".to_string());
                    }
                    let w = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                    let h = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                    let bit_depth = data[8];
                    let color_type = data[9];
                    if w == 0
                        || h == 0
                        || w > MAX_COVER_DIMENSION
                        || h > MAX_COVER_DIMENSION
                        || data[10] != 0
                        || data[11] != 0
                    {
                        return Err(
                            "PNG IHDR has invalid or oversized dimensions, compression, or filter"
                                .to_string(),
                        );
                    }
                    if data[12] != 0 {
                        return Err(
                            "interlaced PNG cover is unsupported by bounded local verifier"
                                .to_string(),
                        );
                    }
                    ihdr = Some((w, h, bit_depth, color_type));
                } else if chunk_type == b"PLTE" {
                    if data.is_empty() || !data.len().is_multiple_of(3) || data.len() > 768 {
                        return Err("PNG PLTE chunk has invalid length".to_string());
                    }
                    saw_plte = true;
                } else if chunk_type == b"IDAT" {
                    if idat_bytes.len().saturating_add(data.len()) > MAX_PNG_IDAT_BYTES {
                        return Err("PNG IDAT compressed size exceeds bounded limit".to_string());
                    }
                    idat_bytes.extend_from_slice(data);
                } else if chunk_type == b"IEND" {
                    if len != 0 {
                        return Err("PNG IEND chunk has non-zero length".to_string());
                    }
                    saw_iend = true;
                    break;
                }
                offset = crc_end;
            }
            let Some((w, h, bit_depth, color_type)) = ihdr else {
                return Err("PNG cover missing IHDR".to_string());
            };
            if !saw_iend || idat_bytes.is_empty() {
                return Err("PNG cover missing IDAT or IEND".to_string());
            }
            let (channels, valid_depth): (u64, bool) = match color_type {
                0 => (1, matches!(bit_depth, 1 | 2 | 4 | 8 | 16)),
                2 => (3, matches!(bit_depth, 8 | 16)),
                3 => (1, matches!(bit_depth, 1 | 2 | 4 | 8)),
                4 => (2, matches!(bit_depth, 8 | 16)),
                6 => (4, matches!(bit_depth, 8 | 16)),
                _ => return Err(format!("PNG unsupported color type {color_type}")),
            };
            if !valid_depth {
                return Err(format!(
                    "PNG invalid bit depth {bit_depth} for color type {color_type}"
                ));
            }
            if color_type == 3 && !saw_plte {
                return Err("indexed PNG cover missing PLTE chunk".to_string());
            }
            let bits_per_row = u64::from(w)
                .checked_mul(channels)
                .and_then(|v| v.checked_mul(u64::from(bit_depth)))
                .ok_or_else(|| "PNG row bit length overflow".to_string())?;
            let row_stride = bits_per_row
                .div_ceil(8)
                .checked_add(1)
                .ok_or_else(|| "PNG row stride overflow".to_string())?;
            let expected_bytes = u64::from(h)
                .checked_mul(row_stride)
                .ok_or_else(|| "PNG decompressed payload size overflow".to_string())?;
            if expected_bytes == 0 || expected_bytes > MAX_COVER_DECODED_BYTES {
                return Err(format!(
                    "PNG decompressed payload size {expected_bytes} exceeds bounded limit"
                ));
            }
            let mut decoder = ZlibDecoder::new(Cursor::new(&idat_bytes)).take(expected_bytes + 1);
            let mut decoded = Vec::new();
            decoder
                .read_to_end(&mut decoded)
                .map_err(|e| format!("PNG IDAT zlib decompression failed: {e}"))?;
            if decoded.len() as u64 != expected_bytes {
                return Err(format!(
                    "PNG decompressed image payload size mismatch (expected {expected_bytes}, got {})",
                    decoded.len()
                ));
            }
            let stride = usize::try_from(row_stride)
                .map_err(|_| "PNG row stride exceeds usize".to_string())?;
            for row in 0..(h as usize) {
                if decoded[row * stride] > 4 {
                    return Err(format!(
                        "PNG scanline {row} has invalid filter byte {}",
                        decoded[row * stride]
                    ));
                }
            }
            Ok(())
        }
        "image/jpeg" => {
            let mut reader = image::ImageReader::with_format(
                Cursor::new(bytes),
                image::ImageFormat::Jpeg,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(MAX_COVER_DIMENSION);
            limits.max_image_height = Some(MAX_COVER_DIMENSION);
            limits.max_alloc = Some(MAX_COVER_DECODED_BYTES);
            reader.limits(limits);
            let img = reader
                .decode()
                .map_err(|e| format!("JPEG cover failed bounded image decode: {e}"))?;
            if img.width() == 0 || img.height() == 0 {
                return Err("JPEG cover has zero dimensions".to_string());
            }
            Ok(())
        }
        "image/webp" | "image/gif" => Err(format!(
            "cover format {mime} is unsupported by bounded local verifier; inspect or convert before recovery"
        )),
        _ => Err(format!("unsupported cover media type {mime}")),
    }
}

fn hash_asset_state(hasher: &mut Sha256, state: &VerifiedAssetState) {
    match state {
        VerifiedAssetState::Verified { content_ref, .. } => {
            hasher.update(b"V");
            hasher.update(content_ref.digest.as_bytes());
            hasher.update(content_ref.byte_length.to_be_bytes());
            hasher.update(content_ref.media_type.as_bytes());
        }
        VerifiedAssetState::EvictedPlaceholder { .. } => hasher.update(b"E"),
        VerifiedAssetState::Missing { .. } => hasher.update(b"M"),
        VerifiedAssetState::Unavailable { reason, .. } => {
            hasher.update(b"U");
            hasher.update(reason.as_bytes());
        }
        VerifiedAssetState::Invalid { reason, .. } => {
            hasher.update(b"X");
            hasher.update(reason.as_bytes());
        }
    }
}

fn validate_materialized_library_ids_and_links(
    lib: &MaterializedLibrary,
    origin: &'static str,
    diagnostics: &mut Vec<RecoveryDiagnostic>,
    unresolved: &mut Vec<UnresolvedItem>,
) {
    for book_id in lib.books.keys() {
        if validate_entity_id("book", book_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "book".to_string(),
                raw_id: book_id.clone(),
            });
        }
    }
    for (id, hl) in &lib.highlights {
        if validate_entity_id("highlight", id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "highlight".to_string(),
                raw_id: id.clone(),
            });
        }
        if validate_entity_id("book", &hl.book_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "book".to_string(),
                raw_id: hl.book_id.clone(),
            });
        } else if !lib.books.contains_key(&hl.book_id)
            && !lib
                .tombstones
                .get("book")
                .is_some_and(|t| t.contains_key(&hl.book_id))
        {
            unresolved.push(UnresolvedItem::OrphanAnnotation {
                origin: origin.to_string(),
                entity_kind: "highlight".to_string(),
                entity_id: id.clone(),
                missing_parent_id: hl.book_id.clone(),
            });
        }
    }
    for (id, bm) in &lib.bookmarks {
        if validate_entity_id("bookmark", id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "bookmark".to_string(),
                raw_id: id.clone(),
            });
        }
        if validate_entity_id("book", &bm.book_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "book".to_string(),
                raw_id: bm.book_id.clone(),
            });
        } else if !lib.books.contains_key(&bm.book_id)
            && !lib
                .tombstones
                .get("book")
                .is_some_and(|t| t.contains_key(&bm.book_id))
        {
            unresolved.push(UnresolvedItem::OrphanAnnotation {
                origin: origin.to_string(),
                entity_kind: "bookmark".to_string(),
                entity_id: id.clone(),
                missing_parent_id: bm.book_id.clone(),
            });
        }
    }
    for (id, vw) in &lib.vocab_words {
        if validate_entity_id("vocab_word", id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "vocab_word".to_string(),
                raw_id: id.clone(),
            });
        }
        if vw.review_count < 0 {
            diagnostics.push(RecoveryDiagnostic::InvalidEntityField {
                origin: origin.to_string(),
                kind: "vocab_word".to_string(),
                entity_id: id.clone(),
                field: "review_count".to_string(),
                detail: format!("negative review_count {}", vw.review_count),
            });
        }
        if validate_entity_id("book", &vw.book_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "book".to_string(),
                raw_id: vw.book_id.clone(),
            });
        } else if !lib.books.contains_key(&vw.book_id)
            && !lib
                .tombstones
                .get("book")
                .is_some_and(|t| t.contains_key(&vw.book_id))
        {
            unresolved.push(UnresolvedItem::OrphanAnnotation {
                origin: origin.to_string(),
                entity_kind: "vocab_word".to_string(),
                entity_id: id.clone(),
                missing_parent_id: vw.book_id.clone(),
            });
        }
    }
    for id in lib.collections.keys() {
        if validate_entity_id("collection", id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "collection".to_string(),
                raw_id: id.clone(),
            });
        }
    }
    for (col_id, book_id) in lib.memberships.keys() {
        if validate_entity_id("collection", col_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "collection".to_string(),
                raw_id: col_id.clone(),
            });
        }
        if validate_entity_id("book", book_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "book".to_string(),
                raw_id: book_id.clone(),
            });
        }
        if !lib.collections.contains_key(col_id) || !lib.books.contains_key(book_id) {
            unresolved.push(UnresolvedItem::BrokenCollectionLink {
                origin: origin.to_string(),
                collection_id: col_id.clone(),
                book_id: book_id.clone(),
            });
        }
    }
    for (id, chat) in &lib.chats {
        if validate_entity_id("chat", id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "chat".to_string(),
                raw_id: id.clone(),
            });
        }
        if validate_entity_id("book", &chat.book_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "book".to_string(),
                raw_id: chat.book_id.clone(),
            });
        } else if !lib.books.contains_key(&chat.book_id)
            && !lib
                .tombstones
                .get("book")
                .is_some_and(|t| t.contains_key(&chat.book_id))
        {
            unresolved.push(UnresolvedItem::OrphanAnnotation {
                origin: origin.to_string(),
                entity_kind: "chat".to_string(),
                entity_id: id.clone(),
                missing_parent_id: chat.book_id.clone(),
            });
        }
    }
    for (id, msg) in &lib.chat_messages {
        if validate_entity_id("chat_message", id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "chat_message".to_string(),
                raw_id: id.clone(),
            });
        }
        if validate_entity_id("chat", &msg.chat_id).is_err() {
            diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                origin: origin.to_string(),
                kind: "chat".to_string(),
                raw_id: msg.chat_id.clone(),
            });
        } else if !lib.chats.contains_key(&msg.chat_id)
            && !lib
                .tombstones
                .get("chat")
                .is_some_and(|t| t.contains_key(&msg.chat_id))
        {
            unresolved.push(UnresolvedItem::OrphanAnnotation {
                origin: origin.to_string(),
                entity_kind: "chat_message".to_string(),
                entity_id: id.clone(),
                missing_parent_id: msg.chat_id.clone(),
            });
        }
    }
    for (entity, ids) in &lib.tombstones {
        for raw_id in ids.keys() {
            if entity == "collection_book" {
                match raw_id.split_once(':') {
                    Some((col, book))
                        if validate_entity_id("collection", col).is_ok()
                            && validate_entity_id("book", book).is_ok() => {}
                    _ => {
                        diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                            origin: origin.to_string(),
                            kind: "collection_book_tombstone".to_string(),
                            raw_id: raw_id.clone(),
                        });
                    }
                }
            } else if validate_entity_id("tombstone", raw_id).is_err() {
                diagnostics.push(RecoveryDiagnostic::IncompatibleEntityId {
                    origin: origin.to_string(),
                    kind: format!("tombstone:{entity}"),
                    raw_id: raw_id.clone(),
                });
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Legacy source inventory & deterministic read-only replay
// -----------------------------------------------------------------------------

/// Inventory an injected read-only legacy source by inspecting all per-device
/// snapshots, JSONL event logs, tombstones, optional legacy `quill.db`, and
/// actual book/cover files without mutating any source bytes.
pub fn inventory_legacy_source(source: &dyn LegacySource) -> RecoveryResult<LegacySourceInventory> {
    let listing = source.list_entries()?;
    let mut unresolved = Vec::new();
    let mut diagnostics = Vec::new();
    let mut fp_hasher = Sha256::new();

    if let Some(ref reason) = listing.listing_incomplete {
        unresolved.push(UnresolvedItem::IncompleteSourceListing {
            reason: reason.clone(),
        });
        fp_hasher.update(b"INCOMPLETE:");
        fp_hasher.update(reason.as_bytes());
    }

    let mut coverage_by_hash: BTreeMap<String, LegacyWriterCoverage> = BTreeMap::new();
    let mut parsed_snapshots: Vec<LegacySnapshot> = Vec::new();
    let mut parsed_events: Vec<LegacyEvent> = Vec::new();
    let mut snapshot_cover_data: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    // 1. Inspect every per-device snapshot.
    let mut snapshots = listing.snapshots.clone();
    snapshots.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    for entry in &snapshots {
        let dev_hash = hash_legacy_device_id(&entry.device_id).as_prefixed_str();
        fp_hasher.update(b"SNAP:");
        fp_hasher.update(entry.rel_path.as_bytes());
        match &entry.availability {
            SourceFileAvailability::EvictedPlaceholder => {
                fp_hasher.update(b":E");
                unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                    kind: "snapshot".to_string(),
                    device_id_hash: dev_hash,
                });
                continue;
            }
            SourceFileAvailability::Unavailable { reason } => {
                fp_hasher.update(b":U:");
                fp_hasher.update(reason.as_bytes());
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "snapshot".to_string(),
                    device_id_hash: dev_hash,
                    reason: reason.clone(),
                });
                continue;
            }
            SourceFileAvailability::Readable => {}
        }

        match source.read_bytes(&entry.rel_path)? {
            SourceReadOutcome::Bytes(bytes) => {
                let file_digest = Sha256Digest::from_bytes(&bytes);
                fp_hasher.update(b":B:");
                fp_hasher.update(file_digest.as_bytes());
                if bytes.is_empty() {
                    unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                        kind: "snapshot".to_string(),
                        device_id_hash: dev_hash,
                        detail: "empty snapshot file".to_string(),
                    });
                    continue;
                }
                match serde_json::from_slice::<LegacySnapshot>(&bytes) {
                    Ok(snap) => {
                        if snap.v != LEGACY_SNAPSHOT_SCHEMA_VERSION {
                            diagnostics.push(RecoveryDiagnostic::UnsupportedLegacyFormat {
                                kind: "snapshot".to_string(),
                                version: snap.v,
                            });
                            unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                                kind: "snapshot".to_string(),
                                device_id_hash: dev_hash,
                                detail: format!("unsupported legacy snapshot version {}", snap.v),
                            });
                            continue;
                        }
                        if snap.device != entry.device_id {
                            unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                                kind: "snapshot".to_string(),
                                device_id_hash: dev_hash,
                                detail: "snapshot device id does not match filename".to_string(),
                            });
                            continue;
                        }
                        for (book_id, row) in &snap.state.books {
                            if let Some(ref b64) = row.cover_data {
                                if !b64.is_empty() {
                                    match base64::engine::general_purpose::STANDARD.decode(b64) {
                                        Ok(decoded) if !decoded.is_empty() => {
                                            snapshot_cover_data.insert(book_id.clone(), decoded);
                                        }
                                        Ok(_) => {
                                            diagnostics.push(RecoveryDiagnostic::InvalidAssetPayload {
                                                book_id: book_id.clone(),
                                                asset_kind: "cover".to_string(),
                                                reason: "snapshot cover_data decoded to empty bytes"
                                                    .to_string(),
                                            });
                                            unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                                                book_id: book_id.clone(),
                                                reason: "snapshot cover_data decoded to empty bytes"
                                                    .to_string(),
                                            });
                                        }
                                        Err(e) => {
                                            diagnostics.push(RecoveryDiagnostic::InvalidAssetPayload {
                                                book_id: book_id.clone(),
                                                asset_kind: "cover".to_string(),
                                                reason: format!(
                                                    "malformed base64 in snapshot cover_data: {e}"
                                                ),
                                            });
                                            unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                                                book_id: book_id.clone(),
                                                reason: format!(
                                                    "malformed base64 in snapshot cover_data: {e}"
                                                ),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        let cov = coverage_by_hash.entry(dev_hash.clone()).or_insert_with(|| {
                            LegacyWriterCoverage {
                                device_id_hash: dev_hash.clone(),
                                snapshot_id: None,
                                snapshot_generated_at: None,
                                snapshot_digest: None,
                                min_event_id: None,
                                max_event_id: None,
                                max_event_ts: None,
                                event_count: 0,
                                log_digest: None,
                            }
                        });
                        cov.snapshot_id = Some(snap.id.clone());
                        cov.snapshot_generated_at = Some(snap.generated_at);
                        cov.snapshot_digest = Some(file_digest.as_prefixed_str());
                        let snap_max_ts = max_snapshot_timestamp(&snap);
                        cov.max_event_ts = match (cov.max_event_ts, snap_max_ts) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        };
                        parsed_snapshots.push(snap);
                    }
                    Err(err) => {
                        unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                            kind: "snapshot".to_string(),
                            device_id_hash: dev_hash,
                            detail: err.to_string(),
                        });
                    }
                }
            }
            SourceReadOutcome::EvictedPlaceholder => {
                fp_hasher.update(b":E");
                unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                    kind: "snapshot".to_string(),
                    device_id_hash: dev_hash,
                });
            }
            SourceReadOutcome::Missing => {
                fp_hasher.update(b":M");
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "snapshot".to_string(),
                    device_id_hash: dev_hash,
                    reason: "snapshot disappeared during inventory".to_string(),
                });
            }
            SourceReadOutcome::Unavailable { reason } => {
                fp_hasher.update(b":U:");
                fp_hasher.update(reason.as_bytes());
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "snapshot".to_string(),
                    device_id_hash: dev_hash,
                    reason,
                });
            }
        }
    }

    // 2. Inspect every per-device JSONL log (never silently dropping truncated
    //    or malformed lines!).
    let mut logs = listing.logs.clone();
    logs.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    for entry in &logs {
        let dev_hash = hash_legacy_device_id(&entry.device_id).as_prefixed_str();
        fp_hasher.update(b"LOG:");
        fp_hasher.update(entry.rel_path.as_bytes());
        match &entry.availability {
            SourceFileAvailability::EvictedPlaceholder => {
                fp_hasher.update(b":E");
                unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                    kind: "log".to_string(),
                    device_id_hash: dev_hash,
                });
                continue;
            }
            SourceFileAvailability::Unavailable { reason } => {
                fp_hasher.update(b":U:");
                fp_hasher.update(reason.as_bytes());
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "log".to_string(),
                    device_id_hash: dev_hash,
                    reason: reason.clone(),
                });
                continue;
            }
            SourceFileAvailability::Readable => {}
        }

        match source.read_bytes(&entry.rel_path)? {
            SourceReadOutcome::Bytes(bytes) => {
                let file_digest = Sha256Digest::from_bytes(&bytes);
                fp_hasher.update(b":B:");
                fp_hasher.update(file_digest.as_bytes());
                let text = match std::str::from_utf8(&bytes) {
                    Ok(s) => s,
                    Err(e) => {
                        unresolved.push(UnresolvedItem::MalformedLegacyLogLine {
                            device_id_hash: dev_hash,
                            line_number: 1,
                            detail: format!("invalid UTF-8 in legacy log: {e}"),
                        });
                        continue;
                    }
                };
                if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                    unresolved.push(UnresolvedItem::MalformedLegacyLogLine {
                        device_id_hash: dev_hash.clone(),
                        line_number: text.lines().count().max(1),
                        detail: "legacy log is truncated (missing trailing newline)".to_string(),
                    });
                }

                let mut min_id: Option<String> = None;
                let mut max_id: Option<String> = None;
                let mut max_ts: Option<i64> = None;
                let mut valid_count = 0u64;

                for (idx, line) in text.lines().enumerate() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<LegacyEvent>(trimmed) {
                        Ok(ev) => {
                            if ev.v != LEGACY_EVENT_SCHEMA_VERSION {
                                diagnostics.push(RecoveryDiagnostic::UnsupportedLegacyFormat {
                                    kind: "event".to_string(),
                                    version: ev.v,
                                });
                                unresolved.push(UnresolvedItem::MalformedLegacyLogLine {
                                    device_id_hash: dev_hash.clone(),
                                    line_number: idx + 1,
                                    detail: format!("unsupported legacy event version {}", ev.v),
                                });
                                continue;
                            }
                            if ev.device != entry.device_id {
                                unresolved.push(UnresolvedItem::MalformedLegacyLogLine {
                                    device_id_hash: dev_hash.clone(),
                                    line_number: idx + 1,
                                    detail: "event device id does not match log filename"
                                        .to_string(),
                                });
                                continue;
                            }
                            min_id = match min_id {
                                Some(prev) if prev <= ev.id => Some(prev),
                                _ => Some(ev.id.clone()),
                            };
                            max_id = match max_id {
                                Some(prev) if prev >= ev.id => Some(prev),
                                _ => Some(ev.id.clone()),
                            };
                            max_ts = Some(max_ts.map_or(ev.ts, |prev| prev.max(ev.ts)));
                            valid_count += 1;
                            parsed_events.push(ev);
                        }
                        Err(err) => {
                            unresolved.push(UnresolvedItem::MalformedLegacyLogLine {
                                device_id_hash: dev_hash.clone(),
                                line_number: idx + 1,
                                detail: err.to_string(),
                            });
                        }
                    }
                }

                let cov = coverage_by_hash.entry(dev_hash.clone()).or_insert_with(|| {
                    LegacyWriterCoverage {
                        device_id_hash: dev_hash.clone(),
                        snapshot_id: None,
                        snapshot_generated_at: None,
                        snapshot_digest: None,
                        min_event_id: None,
                        max_event_id: None,
                        max_event_ts: None,
                        event_count: 0,
                        log_digest: None,
                    }
                });
                cov.min_event_id = min_id;
                cov.max_event_id = max_id;
                cov.max_event_ts = match (cov.max_event_ts, max_ts) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                cov.event_count = valid_count;
                cov.log_digest = Some(file_digest.as_prefixed_str());
            }
            SourceReadOutcome::EvictedPlaceholder => {
                fp_hasher.update(b":E");
                unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                    kind: "log".to_string(),
                    device_id_hash: dev_hash,
                });
            }
            SourceReadOutcome::Missing => {
                fp_hasher.update(b":M");
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "log".to_string(),
                    device_id_hash: dev_hash,
                    reason: "log disappeared during inventory".to_string(),
                });
            }
            SourceReadOutcome::Unavailable { reason } => {
                fp_hasher.update(b":U:");
                fp_hasher.update(reason.as_bytes());
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "log".to_string(),
                    device_id_hash: dev_hash,
                    reason,
                });
            }
        }
    }

    // 3. Replay verified snapshots & events in a disposable in-memory SQLite DB.
    let mut mem_conn = Connection::open_in_memory()?;
    mem_conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
    Db::run_migrations_on(&mem_conn)?;
    let mut observed_legacy_states = BTreeSet::new();

    // Optional pre-event-log `quill.db` (+ optional `quill.db-wal`) at legacy
    // source root (inspected via isolated read-only copy, never touching source bytes).
    let mut legacy_wal_bytes: Option<Vec<u8>> = None;
    let mut legacy_wal_blocked = false;
    if let Some(ref wal_avail) = listing.legacy_db_wal {
        fp_hasher.update(b"LEGACYWAL:");
        match wal_avail {
            SourceFileAvailability::EvictedPlaceholder => {
                fp_hasher.update(b"E");
                legacy_wal_blocked = true;
                unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                    kind: "legacy_db_wal".to_string(),
                    device_id_hash: "legacy_db".to_string(),
                });
            }
            SourceFileAvailability::Unavailable { reason } => {
                fp_hasher.update(b"U:");
                fp_hasher.update(reason.as_bytes());
                legacy_wal_blocked = true;
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "legacy_db_wal".to_string(),
                    device_id_hash: "legacy_db".to_string(),
                    reason: reason.clone(),
                });
            }
            SourceFileAvailability::Readable => match source.read_bytes("quill.db-wal")? {
                SourceReadOutcome::Bytes(bytes) => {
                    let digest = Sha256Digest::from_bytes(&bytes);
                    fp_hasher.update(b"B:");
                    fp_hasher.update(digest.as_bytes());
                    if let Err(detail) = validate_sqlite_wal_bytes(&bytes) {
                        legacy_wal_blocked = true;
                        unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                            kind: "legacy_db_wal".to_string(),
                            device_id_hash: "legacy_db".to_string(),
                            detail,
                        });
                    } else {
                        legacy_wal_bytes = Some(bytes);
                    }
                }
                SourceReadOutcome::EvictedPlaceholder => {
                    fp_hasher.update(b"E");
                    legacy_wal_blocked = true;
                    unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                        kind: "legacy_db_wal".to_string(),
                        device_id_hash: "legacy_db".to_string(),
                    });
                }
                SourceReadOutcome::Missing => {
                    fp_hasher.update(b"M");
                    legacy_wal_blocked = true;
                    unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                        kind: "legacy_db_wal".to_string(),
                        device_id_hash: "legacy_db".to_string(),
                        reason: "listed legacy quill.db-wal disappeared during inventory"
                            .to_string(),
                    });
                }
                SourceReadOutcome::Unavailable { reason } => {
                    fp_hasher.update(b"U:");
                    fp_hasher.update(reason.as_bytes());
                    legacy_wal_blocked = true;
                    unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                        kind: "legacy_db_wal".to_string(),
                        device_id_hash: "legacy_db".to_string(),
                        reason,
                    });
                }
            },
        }
    }

    if let Some(ref db_avail) = listing.legacy_db {
        fp_hasher.update(b"LEGACYDB:");
        match db_avail {
            SourceFileAvailability::EvictedPlaceholder => {
                fp_hasher.update(b"E");
                unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                    kind: "legacy_db".to_string(),
                    device_id_hash: "legacy_db".to_string(),
                });
            }
            SourceFileAvailability::Unavailable { reason } => {
                fp_hasher.update(b"U:");
                fp_hasher.update(reason.as_bytes());
                unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                    kind: "legacy_db".to_string(),
                    device_id_hash: "legacy_db".to_string(),
                    reason: reason.clone(),
                });
            }
            SourceFileAvailability::Readable if !legacy_wal_blocked => {
                match source.read_bytes("quill.db")? {
                    SourceReadOutcome::Bytes(bytes) => {
                        let digest = Sha256Digest::from_bytes(&bytes);
                        fp_hasher.update(b"B:");
                        fp_hasher.update(digest.as_bytes());
                        if let Err(detail) = seed_from_legacy_db_bytes(
                            &mem_conn,
                            &bytes,
                            legacy_wal_bytes.as_deref(),
                            &mut snapshot_cover_data,
                            &mut observed_legacy_states,
                        ) {
                            unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                                kind: "legacy_db".to_string(),
                                device_id_hash: "legacy_db".to_string(),
                                detail,
                            });
                        }
                    }
                    SourceReadOutcome::EvictedPlaceholder => {
                        fp_hasher.update(b"E");
                        unresolved.push(UnresolvedItem::EvictedLegacyMetadata {
                            kind: "legacy_db".to_string(),
                            device_id_hash: "legacy_db".to_string(),
                        });
                    }
                    SourceReadOutcome::Missing => {
                        fp_hasher.update(b"M");
                        unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                            kind: "legacy_db".to_string(),
                            device_id_hash: "legacy_db".to_string(),
                            reason: "listed legacy quill.db disappeared during inventory"
                                .to_string(),
                        });
                    }
                    SourceReadOutcome::Unavailable { reason } => {
                        fp_hasher.update(b"U:");
                        fp_hasher.update(reason.as_bytes());
                        unresolved.push(UnresolvedItem::UnavailableLegacyMetadata {
                            kind: "legacy_db".to_string(),
                            device_id_hash: "legacy_db".to_string(),
                            reason,
                        });
                    }
                }
            }
            SourceFileAvailability::Readable => {
                // WAL sidecar is evicted/unavailable; do not read stale main DB.
                fp_hasher.update(b"WAL_BLOCKED");
            }
        }
    }

    parsed_snapshots.sort_by(|a, b| a.device.cmp(&b.device).then_with(|| a.id.cmp(&b.id)));
    parsed_events.sort_by(|a, b| {
        a.ts.cmp(&b.ts)
            .then_with(|| a.device.cmp(&b.device))
            .then_with(|| a.id.cmp(&b.id))
    });

    let total_snapshots_replayed = parsed_snapshots.len() as u64;
    let total_events_replayed = parsed_events.len() as u64;

    {
        let tx = mem_conn.transaction()?;
        for snap in &parsed_snapshots {
            record_observed_from_snapshot(snap, &mut observed_legacy_states);
            if let Err(detail) = replay_legacy_snapshot(&tx, snap) {
                unresolved.push(UnresolvedItem::MalformedLegacyMetadata {
                    kind: "snapshot".to_string(),
                    device_id_hash: hash_legacy_device_id(&snap.device).as_prefixed_str(),
                    detail,
                });
            }
        }
        for ev in &parsed_events {
            record_observed_from_event(ev, &mut observed_legacy_states);
            if let Err(detail) = replay_legacy_event(&tx, ev) {
                unresolved.push(UnresolvedItem::MalformedLegacyEvent {
                    event_id: ev.id.clone(),
                    detail,
                });
            }
            record_post_event_book_state(&tx, ev, &mut observed_legacy_states)?;
        }
        tx.commit()?;
    }

    // 4. Materialize rows and verify actual book & cover assets from `source`.
    let mut library = MaterializedLibrary {
        observed_legacy_states,
        ..Default::default()
    };
    read_non_book_tables_on(&mem_conn, &mut library)?;

    // Build lookup maps of listed source assets for exact availability checks.
    let mut listed_books: BTreeMap<String, (String, SourceFileAvailability)> = BTreeMap::new();
    for entry in &listing.books {
        listed_books.insert(
            canonical_rel_path_key(&entry.rel_path),
            (entry.rel_path.clone(), entry.availability.clone()),
        );
    }
    let mut listed_covers: BTreeMap<String, (String, SourceFileAvailability)> = BTreeMap::new();
    for entry in &listing.covers {
        listed_covers.insert(
            canonical_rel_path_key(&entry.rel_path),
            (entry.rel_path.clone(), entry.availability.clone()),
        );
    }

    // Fingerprint listed asset directory entries (including evicted/unavailable).
    for (rel, avail) in listed_books.values().chain(listed_covers.values()) {
        fp_hasher.update(b"ASSET:");
        fp_hasher.update(rel.as_bytes());
        match avail {
            SourceFileAvailability::Readable => fp_hasher.update(b":R"),
            SourceFileAvailability::EvictedPlaceholder => fp_hasher.update(b":E"),
            SourceFileAvailability::Unavailable { reason } => {
                fp_hasher.update(b":U:");
                fp_hasher.update(reason.as_bytes());
            }
        }
    }

    struct LegacyRawBookRow {
        id: String,
        title: String,
        author: String,
        description: Option<String>,
        cover_path: Option<String>,
        file_path: String,
        format_raw: String,
        genre: Option<String>,
        status_raw: String,
        progress: i32,
        current_cfi: Option<String>,
        created_at: i64,
        updated_at: i64,
        updated_by_device: String,
    }

    let raw_books: Vec<LegacyRawBookRow> = {
        let mut stmt = mem_conn.prepare(
            "SELECT id, title, author, description, cover_path, file_path, format, genre,
                    status, progress, current_cfi, created_at, updated_at, updated_by_device
             FROM books ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(LegacyRawBookRow {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    author: r.get(2)?,
                    description: r.get(3)?,
                    cover_path: r.get(4)?,
                    file_path: r.get(5)?,
                    format_raw: r.get(6)?,
                    genre: r.get(7)?,
                    status_raw: r.get(8)?,
                    progress: r.get(9)?,
                    current_cfi: r.get(10)?,
                    created_at: r.get(11)?,
                    updated_at: r.get(12)?,
                    updated_by_device: r.get(13)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    for LegacyRawBookRow {
        id,
        title,
        author,
        description,
        cover_path,
        file_path,
        format_raw,
        genre,
        status_raw,
        progress,
        current_cfi,
        created_at,
        updated_at,
        updated_by_device,
    } in raw_books
    {
        let format = parse_strict_book_format(&format_raw);
        if format.is_none() {
            diagnostics.push(RecoveryDiagnostic::UnsupportedBookFormat {
                book_id: id.clone(),
                format: format_raw.clone(),
            });
        }

        let file_asset = resolve_legacy_book_asset(
            source,
            &id,
            &file_path,
            format,
            &listed_books,
            &mut fp_hasher,
        )?;
        match &file_asset {
            VerifiedAssetState::EvictedPlaceholder { .. } => {
                unresolved.push(UnresolvedItem::EvictedBookOriginal {
                    book_id: id.clone(),
                });
            }
            VerifiedAssetState::Missing { .. } => {
                unresolved.push(UnresolvedItem::MissingBookOriginal {
                    book_id: id.clone(),
                });
            }
            VerifiedAssetState::Unavailable { reason, .. } => {
                unresolved.push(UnresolvedItem::UnavailableBookOriginal {
                    book_id: id.clone(),
                    reason: reason.clone(),
                });
            }
            VerifiedAssetState::Invalid { reason, .. } => {
                diagnostics.push(RecoveryDiagnostic::InvalidAssetPayload {
                    book_id: id.clone(),
                    asset_kind: "book_file".to_string(),
                    reason: reason.clone(),
                });
                unresolved.push(UnresolvedItem::UnavailableBookOriginal {
                    book_id: id.clone(),
                    reason: reason.clone(),
                });
            }
            VerifiedAssetState::Verified { .. } => {}
        }

        let cover_asset = resolve_legacy_cover_asset(
            source,
            &id,
            cover_path.as_deref(),
            snapshot_cover_data.get(&id).map(Vec::as_slice),
            &listed_covers,
            &mut fp_hasher,
        )?;
        if let Some(ref cov) = cover_asset {
            match cov {
                VerifiedAssetState::EvictedPlaceholder { .. } => {
                    unresolved.push(UnresolvedItem::EvictedCoverOriginal {
                        book_id: id.clone(),
                    });
                }
                VerifiedAssetState::Unavailable { reason, .. } => {
                    unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                        book_id: id.clone(),
                        reason: reason.clone(),
                    });
                }
                VerifiedAssetState::Invalid { reason, .. } => {
                    diagnostics.push(RecoveryDiagnostic::InvalidAssetPayload {
                        book_id: id.clone(),
                        asset_kind: "cover".to_string(),
                        reason: reason.clone(),
                    });
                    unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                        book_id: id.clone(),
                        reason: reason.clone(),
                    });
                }
                VerifiedAssetState::Missing { rel_path } => {
                    unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                        book_id: id.clone(),
                        reason: format!(
                            "referenced cover {:?} is missing from legacy source",
                            rel_path.as_deref().unwrap_or("")
                        ),
                    });
                }
                VerifiedAssetState::Verified { .. } => {}
            }
        }

        library.books.insert(
            id.clone(),
            MaterializedBook {
                id,
                title,
                author,
                description,
                cover_path,
                file_path,
                format_raw,
                format,
                genre,
                status_raw,
                progress,
                current_cfi,
                created_at,
                updated_at,
                updated_by_device,
                file_asset,
                cover_asset,
            },
        );
    }

    validate_materialized_library_ids_and_links(&library, "legacy", &mut diagnostics, &mut unresolved);

    let fp_digest = fp_hasher.finalize();
    let fp_hex: String = fp_digest.iter().map(|b| format!("{b:02x}")).collect();
    let source_fingerprint = Sha256Digest::parse_canonical(&format!("sha256:{fp_hex}"))?;

    Ok(LegacySourceInventory {
        library,
        writer_coverage: coverage_by_hash,
        unresolved,
        diagnostics,
        source_fingerprint,
        total_events_replayed,
        total_snapshots_replayed,
    })
}

fn max_snapshot_timestamp(snap: &LegacySnapshot) -> Option<i64> {
    let mut max_ts: Option<i64> = Some(snap.generated_at);
    let mut bump = |ts: i64| {
        max_ts = Some(max_ts.map_or(ts, |prev| prev.max(ts)));
    };
    for b in snap.state.books.values() {
        bump(b.updated_at);
    }
    for h in snap.state.highlights.values() {
        bump(h.updated_at);
    }
    for bm in snap.state.bookmarks.values() {
        bump(bm.updated_at);
    }
    for v in snap.state.vocab_words.values() {
        bump(v.updated_at);
    }
    for c in snap.state.collections.values() {
        bump(c.updated_at);
    }
    for cb in snap.state.collection_books.values() {
        bump(cb.updated_at);
    }
    for ch in snap.state.chats.values() {
        bump(ch.updated_at);
    }
    for m in snap.state.chat_messages.values() {
        bump(m.updated_at);
    }
    for list in snap.state.tombstones.values() {
        for t in list {
            bump(t.ts);
        }
    }
    max_ts
}

fn normalize_safe_legacy_book_rel(
    book_id: &str,
    raw_file_path: &str,
    format: Option<BookFormat>,
) -> Result<Vec<String>, String> {
    if raw_file_path.contains("..")
        || raw_file_path.starts_with('/')
        || raw_file_path.starts_with('\\')
        || raw_file_path.contains(':')
    {
        return Err(format!(
            "unsafe or absolute legacy book file_path {raw_file_path:?} rejected"
        ));
    }
    let mut candidates = Vec::new();
    if is_safe_book_rel_path(raw_file_path) {
        candidates.push(raw_file_path.to_string());
    } else {
        return Err(format!(
            "legacy book file_path {raw_file_path:?} is not a safe books/<name> path"
        ));
    }
    if let Some(fmt) = format {
        let by_id = format!("books/{book_id}.{}", fmt.as_str());
        if is_safe_book_rel_path(&by_id) && !candidates.contains(&by_id) {
            candidates.push(by_id);
        }
    }
    Ok(candidates)
}

fn resolve_legacy_book_asset(
    source: &dyn LegacySource,
    book_id: &str,
    raw_file_path: &str,
    format: Option<BookFormat>,
    listed_books: &BTreeMap<String, (String, SourceFileAvailability)>,
    fp_hasher: &mut Sha256,
) -> RecoveryResult<VerifiedAssetState> {
    let candidates = match normalize_safe_legacy_book_rel(book_id, raw_file_path, format) {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => {
            return Ok(VerifiedAssetState::Invalid {
                rel_path: None,
                reason: "legacy book file_path has no safe relative filename".to_string(),
            });
        }
        Err(reason) => {
            return Ok(VerifiedAssetState::Invalid {
                rel_path: None,
                reason,
            });
        }
    };

    let mut chosen_rel = candidates[0].clone();
    for cand in &candidates {
        if let Some((actual_rel, avail)) = listed_books.get(&canonical_rel_path_key(cand)) {
            chosen_rel = actual_rel.clone();
            match avail {
                SourceFileAvailability::EvictedPlaceholder => {
                    return Ok(VerifiedAssetState::EvictedPlaceholder {
                        rel_path: Some(chosen_rel),
                    });
                }
                SourceFileAvailability::Unavailable { reason } => {
                    return Ok(VerifiedAssetState::Unavailable {
                        rel_path: Some(chosen_rel),
                        reason: reason.clone(),
                    });
                }
                SourceFileAvailability::Readable => break,
            }
        }
    }

    match source.read_bytes(&chosen_rel)? {
        SourceReadOutcome::Bytes(bytes) => {
            let digest = Sha256Digest::from_bytes(&bytes);
            fp_hasher.update(b"BOOKBYTES:");
            fp_hasher.update(book_id.as_bytes());
            fp_hasher.update(digest.as_bytes());
            if bytes.is_empty() {
                return Ok(VerifiedAssetState::Invalid {
                    rel_path: Some(chosen_rel),
                    reason: "book payload is empty".to_string(),
                });
            }
            let Some(fmt) = format else {
                return Ok(VerifiedAssetState::Invalid {
                    rel_path: Some(chosen_rel),
                    reason: "unsupported book format".to_string(),
                });
            };
            let sentinel = ObjectKey::blob(
                LibraryId::parse("verify").expect("static library id"),
                digest,
            );
            if let Err(err) = check_blob_payload_allowed(&sentinel, &bytes) {
                return Ok(VerifiedAssetState::Invalid {
                    rel_path: Some(chosen_rel),
                    reason: err.to_string(),
                });
            }
            if let Err(reason) = verify_readable_book_bytes(&bytes, fmt) {
                return Ok(VerifiedAssetState::Invalid {
                    rel_path: Some(chosen_rel),
                    reason,
                });
            }
            match content_ref_from_bytes(&bytes, book_media_type(fmt)) {
                Ok(content_ref) => Ok(VerifiedAssetState::Verified {
                    content_ref,
                    rel_path: Some(chosen_rel),
                    inline_bytes: None,
                }),
                Err(e) => Ok(VerifiedAssetState::Invalid {
                    rel_path: Some(chosen_rel),
                    reason: e.to_string(),
                }),
            }
        }
        SourceReadOutcome::EvictedPlaceholder => Ok(VerifiedAssetState::EvictedPlaceholder {
            rel_path: Some(chosen_rel),
        }),
        SourceReadOutcome::Missing => Ok(VerifiedAssetState::Missing {
            rel_path: Some(chosen_rel),
        }),
        SourceReadOutcome::Unavailable { reason } => Ok(VerifiedAssetState::Unavailable {
            rel_path: Some(chosen_rel),
            reason,
        }),
    }
}

fn resolve_legacy_cover_asset(
    source: &dyn LegacySource,
    book_id: &str,
    cover_path: Option<&str>,
    snapshot_cover_bytes: Option<&[u8]>,
    listed_covers: &BTreeMap<String, (String, SourceFileAvailability)>,
    fp_hasher: &mut Sha256,
) -> RecoveryResult<Option<VerifiedAssetState>> {
    let mut candidates = Vec::new();
    let img_cand = format!("covers/{book_id}.img");
    if is_safe_cover_rel_path(&img_cand) {
        candidates.push(img_cand);
    }
    if let Some(cp) = cover_path.filter(|p| !p.is_empty() && *p != "none") {
        if !is_safe_cover_rel_path(cp) {
            return Ok(Some(VerifiedAssetState::Invalid {
                rel_path: None,
                reason: format!("unsafe or non-relative legacy cover_path {cp:?}"),
            }));
        }
        if !candidates.contains(&cp.to_string()) {
            candidates.push(cp.to_string());
        }
    }

    for cand in &candidates {
        if let Some((actual_rel, avail)) = listed_covers.get(&canonical_rel_path_key(cand)) {
            match avail {
                SourceFileAvailability::EvictedPlaceholder => {
                    return Ok(Some(VerifiedAssetState::EvictedPlaceholder {
                        rel_path: Some(actual_rel.clone()),
                    }));
                }
                SourceFileAvailability::Unavailable { reason } => {
                    return Ok(Some(VerifiedAssetState::Unavailable {
                        rel_path: Some(actual_rel.clone()),
                        reason: reason.clone(),
                    }));
                }
                SourceFileAvailability::Readable => {
                    match source.read_bytes(actual_rel)? {
                        SourceReadOutcome::Bytes(bytes) => {
                            let digest = Sha256Digest::from_bytes(&bytes);
                            fp_hasher.update(b"COVBYTES:");
                            fp_hasher.update(book_id.as_bytes());
                            fp_hasher.update(digest.as_bytes());
                            let state = verify_inline_cover_bytes(&bytes, Some(actual_rel.clone()));
                            return Ok(Some(state));
                        }
                        SourceReadOutcome::EvictedPlaceholder => {
                            return Ok(Some(VerifiedAssetState::EvictedPlaceholder {
                                rel_path: Some(actual_rel.clone()),
                            }));
                        }
                        SourceReadOutcome::Unavailable { reason } => {
                            return Ok(Some(VerifiedAssetState::Unavailable {
                                rel_path: Some(actual_rel.clone()),
                                reason,
                            }));
                        }
                        SourceReadOutcome::Missing => {}
                    }
                }
            }
        }
    }

    if let Some(bytes) = snapshot_cover_bytes {
        if !bytes.is_empty() {
            let digest = Sha256Digest::from_bytes(bytes);
            fp_hasher.update(b"SNAPCOV:");
            fp_hasher.update(book_id.as_bytes());
            fp_hasher.update(digest.as_bytes());
            return Ok(Some(verify_inline_cover_bytes(bytes, None)));
        }
    }

    // If `cover_path` was explicitly set (and != "none") yet no cover exists in
    // source, report `Missing` so callers can detect or backfill from local.
    if let Some(cp) = cover_path.filter(|p| !p.is_empty() && *p != "none") {
        let _ = detect_image_media_type(&[]);
        return Ok(Some(VerifiedAssetState::Missing {
            rel_path: Some(cp.to_string()),
        }));
    }

    Ok(None)
}

fn validate_sqlite_wal_bytes(wal_bytes: &[u8]) -> Result<(), String> {
    if wal_bytes.is_empty() {
        return Ok(());
    }
    if wal_bytes.len() < 32 {
        return Err(format!(
            "legacy quill.db-wal is truncated ({} bytes < 32-byte WAL header)",
            wal_bytes.len()
        ));
    }
    let magic = u32::from_be_bytes([wal_bytes[0], wal_bytes[1], wal_bytes[2], wal_bytes[3]]);
    let big_endian_cksum = match magic {
        0x377f_0682 => false,
        0x377f_0683 => true,
        other => {
            return Err(format!(
                "legacy quill.db-wal has invalid WAL magic 0x{other:08x}"
            ));
        }
    };
    let fmt_version = u32::from_be_bytes([wal_bytes[4], wal_bytes[5], wal_bytes[6], wal_bytes[7]]);
    if fmt_version != 3_007_000 {
        return Err(format!(
            "legacy quill.db-wal has unsupported WAL format version {fmt_version}"
        ));
    }
    let raw_page_size =
        u32::from_be_bytes([wal_bytes[8], wal_bytes[9], wal_bytes[10], wal_bytes[11]]);
    let page_size: usize = if raw_page_size == 1 {
        65_536
    } else if (512..=65_536).contains(&raw_page_size) && raw_page_size.is_power_of_two() {
        raw_page_size as usize
    } else {
        return Err(format!(
            "legacy quill.db-wal has invalid page size {raw_page_size}"
        ));
    };

    // Verify SQLite WAL header checksum over bytes 0..24.
    let mut s0 = 0u32;
    let mut s1 = 0u32;
    for chunk in wal_bytes[0..24].as_chunks::<8>().0 {
        let (x0, x1) = if big_endian_cksum {
            (
                u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
            )
        } else {
            (
                u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
            )
        };
        s0 = s0.wrapping_add(x0).wrapping_add(s1);
        s1 = s1.wrapping_add(x1).wrapping_add(s0);
    }
    let stored_s0 = u32::from_be_bytes([wal_bytes[24], wal_bytes[25], wal_bytes[26], wal_bytes[27]]);
    let stored_s1 = u32::from_be_bytes([wal_bytes[28], wal_bytes[29], wal_bytes[30], wal_bytes[31]]);
    if s0 != stored_s0 || s1 != stored_s1 {
        return Err("legacy quill.db-wal header checksum mismatch".to_string());
    }

    let frame_size = 24usize + page_size;
    let payload_len = wal_bytes.len() - 32;
    if !payload_len.is_multiple_of(frame_size) {
        return Err(format!(
            "legacy quill.db-wal is truncated: {} trailing bytes after header is not a multiple of frame size {}",
            payload_len, frame_size
        ));
    }

    let wal_checksum_step = |mut a: u32, mut b: u32, slice: &[u8]| -> (u32, u32) {
        for chunk in slice.as_chunks::<8>().0 {
            let (x0, x1) = if big_endian_cksum {
                (
                    u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                    u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                )
            } else {
                (
                    u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                    u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                )
            };
            a = a.wrapping_add(x0).wrapping_add(b);
            b = b.wrapping_add(x1).wrapping_add(a);
        }
        (a, b)
    };

    let header_salt1 = &wal_bytes[16..20];
    let header_salt2 = &wal_bytes[20..24];
    let mut running_s0 = stored_s0;
    let mut running_s1 = stored_s1;
    let mut seen_old_salt = false;
    let mut valid_frames = 0usize;
    let mut uncommitted_in_tx = false;

    for (idx, frame) in wal_bytes[32..].chunks_exact(frame_size).enumerate() {
        let pgno = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
        if pgno == 0 {
            return Err(format!(
                "legacy quill.db-wal frame {idx} has invalid zero page number"
            ));
        }
        let db_size = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]);
        let salt_matches = &frame[8..12] == header_salt1 && &frame[12..16] == header_salt2;
        if !salt_matches {
            if uncommitted_in_tx {
                return Err(format!(
                    "legacy quill.db-wal frame {idx} has salt mismatch inside uncommitted transaction"
                ));
            }
            if valid_frames == 0 {
                return Err(format!(
                    "legacy quill.db-wal frame {idx} has salt mismatch (non-empty WAL would be ignored by SQLite)"
                ));
            }
            seen_old_salt = true;
            continue;
        }
        if seen_old_salt {
            return Err(format!(
                "legacy quill.db-wal frame {idx} has salt discontinuity after older frames"
            ));
        }

        let (c0, c1) = wal_checksum_step(running_s0, running_s1, &frame[0..8]);
        let (c0, c1) = wal_checksum_step(c0, c1, &frame[24..]);
        let frame_s0 = u32::from_be_bytes([frame[16], frame[17], frame[18], frame[19]]);
        let frame_s1 = u32::from_be_bytes([frame[20], frame[21], frame[22], frame[23]]);
        if c0 != frame_s0 || c1 != frame_s1 {
            return Err(format!(
                "legacy quill.db-wal frame {idx} checksum mismatch (corrupted WAL frame would be silently ignored by SQLite)"
            ));
        }
        running_s0 = c0;
        running_s1 = c1;
        valid_frames += 1;
        uncommitted_in_tx = db_size == 0;
    }
    if uncommitted_in_tx {
        return Err(
            "legacy quill.db-wal ends with an uncommitted/truncated transaction".to_string(),
        );
    }
    Ok(())
}

fn seed_from_legacy_db_bytes(
    mem_conn: &Connection,
    bytes: &[u8],
    wal_bytes: Option<&[u8]>,
    snapshot_cover_data: &mut BTreeMap<String, Vec<u8>>,
    observed_legacy_states: &mut BTreeSet<String>,
) -> Result<(), String> {
    if bytes.len() < 16 || &bytes[..16] != b"SQLite format 3\0" {
        return Err("legacy quill.db does not have a valid SQLite header".to_string());
    }
    if let Some(wb) = wal_bytes {
        validate_sqlite_wal_bytes(wb)?;
    }
    let tmp_dir = std::env::temp_dir().join(format!("quill-legacy-db-probe-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    let tmp_db = tmp_dir.join("quill.db");
    let res = (|| -> Result<(), String> {
        fs::write(&tmp_db, bytes).map_err(|e| e.to_string())?;
        if let Some(wb) = wal_bytes {
            fs::write(tmp_dir.join("quill.db-wal"), wb).map_err(|e| e.to_string())?;
        }
        let src = Connection::open(&tmp_db).map_err(|e| e.to_string())?;
        let integrity: String = src
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if integrity != "ok" {
            return Err(format!("legacy quill.db failed integrity_check: {integrity}"));
        }
        Db::run_migrations_on(&src).map_err(|e| e.to_string())?;

        // Copy all synced entity rows and tombstones into the in-memory replay DB.
        let mut stmt = src
            .prepare(
                "SELECT id, title, author, description, cover_path, file_path, format, genre, pages,
                        status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data
                 FROM books",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let id: String = r.get(0).map_err(|e| e.to_string())?;
            let title: String = r.get(1).map_err(|e| e.to_string())?;
            let author: String = r.get(2).map_err(|e| e.to_string())?;
            let description: Option<String> = r.get(3).map_err(|e| e.to_string())?;
            let cover_path: Option<String> = r.get(4).map_err(|e| e.to_string())?;
            let file_path: String = r.get(5).map_err(|e| e.to_string())?;
            let format: String = r.get(6).map_err(|e| e.to_string())?;
            let genre: Option<String> = r.get(7).map_err(|e| e.to_string())?;
            let pages: Option<i64> = r.get(8).map_err(|e| e.to_string())?;
            let status: String = r.get(9).map_err(|e| e.to_string())?;
            let progress: i32 = r.get(10).map_err(|e| e.to_string())?;
            let current_cfi: Option<String> = r.get(11).map_err(|e| e.to_string())?;
            let created_at: i64 = r.get(12).map_err(|e| e.to_string())?;
            let updated_at: i64 = r.get(13).map_err(|e| e.to_string())?;
            let updated_by_device: String = r.get(14).map_err(|e| e.to_string())?;
            let cov: Option<Vec<u8>> = r.get(15).map_err(|e| e.to_string())?;
            if let Some(b) = cov.filter(|b| !b.is_empty()) {
                snapshot_cover_data.insert(id.clone(), b);
            }
            if updated_by_device != PRE_SYNC_DEVICE_SENTINEL {
                let dhash = hash_legacy_device_id(&updated_by_device).as_prefixed_str();
                record_book_observed_fields(
                    observed_legacy_states,
                    &id,
                    &title,
                    &author,
                    description.as_deref(),
                    genre.as_deref(),
                    &status,
                    progress,
                    current_cfi.as_deref(),
                    updated_at,
                    &dhash,
                );
            }
            mem_conn
                .execute(
                    "INSERT OR IGNORE INTO books
                     (id, title, author, description, cover_path, file_path, format, genre, pages,
                      status, progress, current_cfi, created_at, updated_at, updated_by_device)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                    params![
                        id,
                        title,
                        author,
                        description,
                        cover_path,
                        file_path,
                        format,
                        genre,
                        pages,
                        status,
                        progress,
                        current_cfi,
                        created_at,
                        updated_at,
                        updated_by_device,
                    ],
                )
                .map_err(|e| e.to_string())?;
        }
        drop(rows);
        drop(stmt);

        copy_simple_table(
            &src,
            mem_conn,
            "SELECT id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device FROM highlights",
            "INSERT OR IGNORE INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            9,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT id, book_id, cfi, label, created_at, updated_at FROM bookmarks",
            "INSERT OR IGNORE INTO bookmarks (id, book_id, cfi, label, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6)",
            6,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT id, book_id, word, definition, context_sentence, context_explanation, cfi, mastery, review_count, next_review_at, created_at, updated_at, updated_by_device FROM vocab_words",
            "INSERT OR IGNORE INTO vocab_words (id, book_id, word, definition, context_sentence, context_explanation, cfi, mastery, review_count, next_review_at, created_at, updated_at, updated_by_device) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            13,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT id, name, sort_order, created_at, updated_at, updated_by_device FROM collections",
            "INSERT OR IGNORE INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device) VALUES (?1,?2,?3,?4,?5,?6)",
            6,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT collection_id, book_id, created_at, updated_at, updated_by_device FROM collection_books",
            "INSERT OR IGNORE INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device) VALUES (?1,?2,?3,?4,?5)",
            5,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device FROM chats",
            "INSERT OR IGNORE INTO chats (id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            9,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT id, chat_id, role, content, context, metadata, created_at, updated_at FROM chat_messages",
            "INSERT OR IGNORE INTO chat_messages (id, chat_id, role, content, context, metadata, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            8,
        )?;
        copy_simple_table(
            &src,
            mem_conn,
            "SELECT entity, id, ts FROM _tombstones",
            "INSERT OR IGNORE INTO _tombstones (entity, id, ts) VALUES (?1,?2,?3)",
            3,
        )?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

fn copy_simple_table(
    src: &Connection,
    dst: &Connection,
    select_sql: &str,
    insert_sql: &str,
    cols: usize,
) -> Result<(), String> {
    let mut stmt = src.prepare(select_sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let mut vals = Vec::with_capacity(cols);
        for i in 0..cols {
            let v: rusqlite::types::Value = r.get(i).map_err(|e| e.to_string())?;
            vals.push(v);
        }
        dst.execute(insert_sql, rusqlite::params_from_iter(vals.iter()))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Retired legacy snapshot & event replay semantics (read-only in-memory DB)
// -----------------------------------------------------------------------------

fn legacy_is_tombstoned(tx: &Transaction<'_>, entity: &str, id: &str) -> RecoveryResult<bool> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM _tombstones WHERE entity = ?1 AND id = ?2)",
        params![entity, id],
        |r| r.get(0),
    )?;
    Ok(exists)
}

fn legacy_insert_tombstone(
    tx: &Transaction<'_>,
    entity: &str,
    id: &str,
    ts: i64,
) -> RecoveryResult<()> {
    tx.execute(
        "INSERT INTO _tombstones (entity, id, ts) VALUES (?1, ?2, ?3)
         ON CONFLICT(entity, id) DO UPDATE SET ts = MAX(_tombstones.ts, excluded.ts)",
        params![entity, id, ts],
    )?;
    Ok(())
}

fn legacy_cascade_delete(
    tx: &Transaction<'_>,
    entity: &str,
    id: &str,
    ts: i64,
) -> RecoveryResult<()> {
    match entity {
        "book" => {
            tx.execute("DELETE FROM bookmarks WHERE book_id = ?1", params![id])?;
            tx.execute("DELETE FROM highlights WHERE book_id = ?1", params![id])?;
            tx.execute("DELETE FROM vocab_words WHERE book_id = ?1", params![id])?;
            tx.execute("DELETE FROM collection_books WHERE book_id = ?1", params![id])?;
            tx.execute("DELETE FROM book_settings WHERE book_id = ?1", params![id])?;
            let chat_ids: Vec<String> = {
                let mut stmt = tx.prepare("SELECT id FROM chats WHERE book_id = ?1")?;
                let out = stmt
                    .query_map(params![id], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out
            };
            for chat_id in &chat_ids {
                tx.execute(
                    "DELETE FROM chat_messages WHERE chat_id = ?1",
                    params![chat_id],
                )?;
                legacy_insert_tombstone(tx, "chat", chat_id, ts)?;
            }
            tx.execute("DELETE FROM chats WHERE book_id = ?1", params![id])?;
            tx.execute("DELETE FROM books WHERE id = ?1", params![id])?;
        }
        "collection" => {
            let pairs: Vec<String> = {
                let mut stmt =
                    tx.prepare("SELECT book_id FROM collection_books WHERE collection_id = ?1")?;
                let out = stmt
                    .query_map(params![id], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out
            };
            for book_id in pairs {
                legacy_insert_tombstone(tx, "collection_book", &format!("{id}:{book_id}"), ts)?;
            }
            tx.execute(
                "DELETE FROM collection_books WHERE collection_id = ?1",
                params![id],
            )?;
            tx.execute("DELETE FROM collections WHERE id = ?1", params![id])?;
        }
        "chat" => {
            tx.execute("DELETE FROM chat_messages WHERE chat_id = ?1", params![id])?;
            tx.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
        }
        "collection_book" => {
            if let Some((col, book)) = id.split_once(':') {
                tx.execute(
                    "DELETE FROM collection_books WHERE collection_id = ?1 AND book_id = ?2",
                    params![col, book],
                )?;
            }
        }
        "highlight" => {
            tx.execute("DELETE FROM highlights WHERE id = ?1", params![id])?;
        }
        "bookmark" => {
            tx.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
        }
        "vocab" => {
            tx.execute("DELETE FROM vocab_words WHERE id = ?1", params![id])?;
        }
        "chat_message" => {
            tx.execute("DELETE FROM chat_messages WHERE id = ?1", params![id])?;
        }
        _ => {}
    }
    Ok(())
}

fn replay_legacy_snapshot(tx: &Transaction<'_>, snap: &LegacySnapshot) -> Result<(), String> {
    for (entity, list) in &snap.state.tombstones {
        for t in list {
            legacy_cascade_delete(tx, entity, &t.id, t.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, entity, &t.id, t.ts).map_err(|e| e.to_string())?;
        }
    }

    for (id, row) in &snap.state.books {
        if legacy_is_tombstoned(tx, "book", id).map_err(|e| e.to_string())? {
            continue;
        }
        let existing_fmt: Option<String> = tx
            .query_row("SELECT format FROM books WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(prev_fmt) = existing_fmt {
            if !prev_fmt.eq_ignore_ascii_case(&row.format) {
                return Err(format!(
                    "conflicting legacy book format for {id}: {prev_fmt:?} vs {:?}",
                    row.format
                ));
            }
        }
        upsert_legacy_book(tx, id, row).map_err(|e| e.to_string())?;
    }
    for (id, row) in &snap.state.highlights {
        if legacy_is_tombstoned(tx, "highlight", id).map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "book", &row.book_id).map_err(|e| e.to_string())?
        {
            continue;
        }
        let existing_anchor: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT book_id, cfi_range, text_content FROM highlights WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((prev_book, prev_cfi, prev_text)) = existing_anchor {
            if prev_book != row.book_id || prev_cfi != row.cfi_range || prev_text != row.text_content {
                return Err(format!(
                    "conflicting legacy highlight anchor for {id}: ({prev_book}, {prev_cfi}) vs ({}, {})",
                    row.book_id, row.cfi_range
                ));
            }
        }
        tx.execute(
            "INSERT INTO highlights
             (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               color = excluded.color,
               note = excluded.note,
               updated_at = excluded.updated_at,
               updated_by_device = excluded.updated_by_device
             WHERE highlights.updated_at < excluded.updated_at
                OR (highlights.updated_at = excluded.updated_at
                    AND highlights.updated_by_device < excluded.updated_by_device)",
            params![
                id,
                row.book_id,
                row.cfi_range,
                row.color,
                row.note,
                row.text_content,
                row.created_at,
                row.updated_at,
                row.updated_by_device,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    for (id, row) in &snap.state.bookmarks {
        if legacy_is_tombstoned(tx, "bookmark", id).map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "book", &row.book_id).map_err(|e| e.to_string())?
        {
            continue;
        }
        let existing_anchor: Option<(String, String)> = tx
            .query_row(
                "SELECT book_id, cfi FROM bookmarks WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((prev_book, prev_cfi)) = existing_anchor {
            if prev_book != row.book_id || prev_cfi != row.cfi {
                return Err(format!(
                    "conflicting legacy bookmark anchor for {id}: ({prev_book}, {prev_cfi}) vs ({}, {})",
                    row.book_id, row.cfi
                ));
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO bookmarks (id, book_id, cfi, label, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, row.book_id, row.cfi, row.label, row.created_at, row.updated_at],
        )
        .map_err(|e| e.to_string())?;
    }
    for (id, row) in &snap.state.vocab_words {
        if legacy_is_tombstoned(tx, "vocab", id).map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "book", &row.book_id).map_err(|e| e.to_string())?
        {
            continue;
        }
        let existing_anchor: Option<(String, String)> = tx
            .query_row(
                "SELECT book_id, word FROM vocab_words WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((prev_book, prev_word)) = existing_anchor {
            if prev_book != row.book_id || prev_word != row.word {
                return Err(format!(
                    "conflicting legacy vocab anchor for {id}: ({prev_book}, {prev_word}) vs ({}, {})",
                    row.book_id, row.word
                ));
            }
        }
        tx.execute(
            "INSERT INTO vocab_words
             (id, book_id, word, definition, context_sentence, context_explanation, cfi,
              mastery, review_count, next_review_at, created_at, updated_at, updated_by_device)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
               mastery = excluded.mastery,
               review_count = excluded.review_count,
               next_review_at = excluded.next_review_at,
               updated_at = excluded.updated_at,
               updated_by_device = excluded.updated_by_device
             WHERE vocab_words.updated_at < excluded.updated_at
                OR (vocab_words.updated_at = excluded.updated_at
                    AND vocab_words.updated_by_device < excluded.updated_by_device)",
            params![
                id,
                row.book_id,
                row.word,
                row.definition,
                row.context_sentence,
                row.context_explanation,
                row.cfi,
                row.mastery,
                row.review_count,
                row.next_review_at,
                row.created_at,
                row.updated_at,
                row.updated_by_device,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    for (id, row) in &snap.state.collections {
        if legacy_is_tombstoned(tx, "collection", id).map_err(|e| e.to_string())? {
            continue;
        }
        tx.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               sort_order = excluded.sort_order,
               updated_at = excluded.updated_at,
               updated_by_device = excluded.updated_by_device
             WHERE collections.updated_at < excluded.updated_at
                OR (collections.updated_at = excluded.updated_at
                    AND collections.updated_by_device < excluded.updated_by_device)",
            params![
                id,
                row.name,
                row.sort_order,
                row.created_at,
                row.updated_at,
                row.updated_by_device,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    for (key, row) in &snap.state.collection_books {
        if legacy_is_tombstoned(tx, "collection_book", key).map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "collection", &row.collection_id)
                .map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "book", &row.book_id).map_err(|e| e.to_string())?
        {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO collection_books
             (collection_id, book_id, created_at, updated_at, updated_by_device)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                row.collection_id,
                row.book_id,
                row.created_at,
                row.updated_at,
                row.updated_by_device,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    for (id, row) in &snap.state.chats {
        if legacy_is_tombstoned(tx, "chat", id).map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "book", &row.book_id).map_err(|e| e.to_string())?
        {
            continue;
        }
        let existing_book: Option<String> = tx
            .query_row("SELECT book_id FROM chats WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(prev_book) = existing_book {
            if prev_book != row.book_id {
                return Err(format!(
                    "conflicting legacy chat anchor for {id}: {prev_book} vs {}",
                    row.book_id
                ));
            }
        }
        tx.execute(
            "INSERT INTO chats
             (id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title,
               pinned = excluded.pinned,
               updated_at = excluded.updated_at,
               updated_by_device = excluded.updated_by_device
             WHERE chats.updated_at < excluded.updated_at
                OR (chats.updated_at = excluded.updated_at
                    AND chats.updated_by_device < excluded.updated_by_device)",
            params![
                id,
                row.book_id,
                row.title,
                row.model,
                i64::from(row.pinned),
                row.metadata,
                row.created_at,
                row.updated_at,
                row.updated_by_device,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    for (id, row) in &snap.state.chat_messages {
        if legacy_is_tombstoned(tx, "chat_message", id).map_err(|e| e.to_string())?
            || legacy_is_tombstoned(tx, "chat", &row.chat_id).map_err(|e| e.to_string())?
        {
            continue;
        }
        let existing_anchor: Option<(String, String, String)> = tx
            .query_row(
                "SELECT chat_id, role, content FROM chat_messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((prev_chat, prev_role, prev_content)) = existing_anchor {
            if prev_chat != row.chat_id || prev_role != row.role || prev_content != row.content {
                return Err(format!(
                    "conflicting legacy chat_message anchor for {id}: chat {prev_chat} vs {}",
                    row.chat_id
                ));
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO chat_messages
             (id, chat_id, role, content, context, metadata, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                row.chat_id,
                row.role,
                row.content,
                row.context,
                row.metadata,
                row.created_at,
                row.updated_at,
            ],
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn upsert_legacy_book(tx: &Transaction<'_>, id: &str, row: &LegacyBookRow) -> RecoveryResult<()> {
    tx.execute(
        "INSERT INTO books
         (id, title, author, description, cover_path, file_path, genre, pages, format,
          status, progress, current_cfi, created_at, updated_at, updated_by_device)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(id) DO UPDATE SET
           title = excluded.title,
           author = excluded.author,
           description = excluded.description,
           cover_path = excluded.cover_path,
           file_path = excluded.file_path,
           genre = excluded.genre,
           status = excluded.status,
           progress = excluded.progress,
           current_cfi = excluded.current_cfi,
           updated_at = excluded.updated_at,
           updated_by_device = excluded.updated_by_device
         WHERE books.updated_at < excluded.updated_at
            OR (books.updated_at = excluded.updated_at
                AND books.updated_by_device < excluded.updated_by_device)",
        params![
            id,
            row.title,
            row.author,
            row.description,
            row.cover_path,
            row.file_path,
            row.genre,
            row.pages,
            row.format,
            row.status,
            row.progress,
            row.current_cfi,
            row.created_at,
            row.updated_at,
            row.updated_by_device,
        ],
    )?;
    Ok(())
}

fn replay_legacy_event(tx: &Transaction<'_>, ev: &LegacyEvent) -> Result<(), String> {
    match &ev.body {
        LegacyEventBody::BookImport(p) => {
            if legacy_is_tombstoned(tx, "book", &p.id).map_err(|e| e.to_string())? {
                return Ok(());
            }
            if let Some(existing_fmt) = tx
                .query_row("SELECT format FROM books WHERE id = ?1", params![p.id], |r| {
                    r.get::<_, String>(0)
                })
                .optional()
                .map_err(|e| e.to_string())?
            {
                if !existing_fmt.eq_ignore_ascii_case(&p.format) {
                    return Err(format!(
                        "anchor mismatch replaying book.import for {}: existing format {:?} vs {:?}",
                        p.id, existing_fmt, p.format
                    ));
                }
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO books
                 (id, title, author, description, cover_path, file_path, format, genre, pages,
                  status, progress, current_cfi, created_at, updated_at, updated_by_device)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'unread', 0, NULL, ?10, ?10, ?11)",
                params![
                    p.id,
                    p.title,
                    p.author,
                    p.description,
                    p.cover_path,
                    p.file_path,
                    p.format,
                    p.genre,
                    p.pages,
                    ev.ts,
                    ev.device,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::BookDelete { id } => {
            legacy_cascade_delete(tx, "book", id, ev.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "book", id, ev.ts).map_err(|e| e.to_string())?;
        }
        LegacyEventBody::BookProgressSet {
            book,
            progress,
            cfi,
        } => {
            tx.execute(
                "UPDATE books
                 SET progress = ?1, current_cfi = ?2, updated_at = ?3, updated_by_device = ?4
                 WHERE id = ?5
                   AND (updated_at < ?3 OR (updated_at = ?3 AND updated_by_device < ?4))",
                params![progress, cfi, ev.ts, ev.device, book],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::BookStatusSet { book, status } => {
            // Preserve the exact legacy bug where same-ms status + progress
            // could leave finished < 100, then normalize on M2 projection.
            tx.execute(
                "UPDATE books
                 SET status = ?1, updated_at = ?2, updated_by_device = ?3
                 WHERE id = ?4
                   AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device < ?3))",
                params![status, ev.ts, ev.device, book],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::BookMetadataSet { book, field, value } => {
            // Faithfully matches retired 7c6a588 merge.rs::apply_book_metadata:
            // allows title/author/description/cover_path/genre/file_path/pages
            // and uses `<=` on updated_by_device so multi-field edits emitted at
            // the same `(ts, device)` all land.
            match field.as_str() {
                "title" | "author" | "file_path" => {
                    let s = value
                        .as_str()
                        .ok_or_else(|| format!("book.metadata.set {field} requires string"))?;
                    tx.execute(
                        &format!(
                            "UPDATE books
                             SET {field} = ?1, updated_at = ?2, updated_by_device = ?3
                             WHERE id = ?4
                               AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device <= ?3))"
                        ),
                        params![s, ev.ts, ev.device, book],
                    )
                    .map_err(|e| e.to_string())?;
                }
                "description" | "genre" | "cover_path" => {
                    let s: Option<&str> = match value {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(s) => Some(s.as_str()),
                        _ => {
                            return Err(format!(
                                "book.metadata.set {field} requires string or null"
                            ));
                        }
                    };
                    tx.execute(
                        &format!(
                            "UPDATE books
                             SET {field} = ?1, updated_at = ?2, updated_by_device = ?3
                             WHERE id = ?4
                               AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device <= ?3))"
                        ),
                        params![s, ev.ts, ev.device, book],
                    )
                    .map_err(|e| e.to_string())?;
                }
                "pages" => {
                    let int_val: Option<i64> = match value {
                        serde_json::Value::Null => None,
                        serde_json::Value::Number(n) => {
                            n.as_i64().or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
                        }
                        _ => {
                            return Err("book.metadata.set pages requires integer or null".into());
                        }
                    };
                    tx.execute(
                        "UPDATE books
                         SET pages = ?1, updated_at = ?2, updated_by_device = ?3
                         WHERE id = ?4
                           AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device <= ?3))",
                        params![int_val, ev.ts, ev.device, book],
                    )
                    .map_err(|e| e.to_string())?;
                }
                other => {
                    return Err(format!("unknown book.metadata.set field {other:?}"));
                }
            }
        }
        LegacyEventBody::HighlightAdd(p) => {
            if legacy_is_tombstoned(tx, "highlight", &p.id).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "book", &p.book_id).map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            if let Some((eb, ecfi, etext)) = tx
                .query_row(
                    "SELECT book_id, cfi_range, text_content FROM highlights WHERE id = ?1",
                    params![p.id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?
            {
                if eb != p.book_id || ecfi != p.cfi_range || etext != p.text_content {
                    return Err(format!(
                        "anchor mismatch replaying highlight.add for {}: existing ({eb}, {ecfi}) vs ({}, {})",
                        p.id, p.book_id, p.cfi_range
                    ));
                }
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO highlights
                 (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
                params![
                    p.id,
                    p.book_id,
                    p.cfi_range,
                    p.color,
                    p.note,
                    p.text_content,
                    ev.ts,
                    ev.device,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::HighlightDelete { id } => {
            legacy_cascade_delete(tx, "highlight", id, ev.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "highlight", id, ev.ts).map_err(|e| e.to_string())?;
        }
        LegacyEventBody::HighlightColorSet { id, color } => {
            tx.execute(
                "UPDATE highlights
                 SET color = ?1, updated_at = ?2, updated_by_device = ?3
                 WHERE id = ?4
                   AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device < ?3))",
                params![color, ev.ts, ev.device, id],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::HighlightNoteSet { id, note } => {
            tx.execute(
                "UPDATE highlights
                 SET note = ?1, updated_at = ?2, updated_by_device = ?3
                 WHERE id = ?4
                   AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device < ?3))",
                params![note, ev.ts, ev.device, id],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::BookmarkAdd(p) => {
            if legacy_is_tombstoned(tx, "bookmark", &p.id).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "book", &p.book_id).map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            if let Some((eb, ecfi)) = tx
                .query_row(
                    "SELECT book_id, cfi FROM bookmarks WHERE id = ?1",
                    params![p.id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?
            {
                if eb != p.book_id || ecfi != p.cfi {
                    return Err(format!(
                        "anchor mismatch replaying bookmark.add for {}",
                        p.id
                    ));
                }
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO bookmarks (id, book_id, cfi, label, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![p.id, p.book_id, p.cfi, p.label, ev.ts],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::BookmarkDelete { id } => {
            legacy_cascade_delete(tx, "bookmark", id, ev.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "bookmark", id, ev.ts).map_err(|e| e.to_string())?;
        }
        LegacyEventBody::VocabAdd(p) => {
            if legacy_is_tombstoned(tx, "vocab", &p.id).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "book", &p.book_id).map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            if let Some((eb, ew, edef, ecs, ece, ecfi)) = tx
                .query_row(
                    "SELECT book_id, word, definition, context_sentence, context_explanation, cfi
                     FROM vocab_words WHERE id = ?1",
                    params![p.id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| e.to_string())?
            {
                if eb != p.book_id
                    || ew != p.word
                    || edef != p.definition
                    || ecs != p.context_sentence
                    || ece != p.context_explanation
                    || ecfi != p.cfi
                {
                    return Err(format!("anchor mismatch replaying vocab.add for {}", p.id));
                }
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO vocab_words
                 (id, book_id, word, definition, context_sentence, context_explanation, cfi,
                  mastery, review_count, next_review_at, created_at, updated_at, updated_by_device)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12)",
                params![
                    p.id,
                    p.book_id,
                    p.word,
                    p.definition,
                    p.context_sentence,
                    p.context_explanation,
                    p.cfi,
                    p.mastery,
                    p.review_count,
                    p.next_review_at,
                    ev.ts,
                    ev.device,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::VocabMasterySet {
            id,
            mastery,
            next_review_at,
            review_count,
        } => {
            tx.execute(
                "UPDATE vocab_words
                 SET mastery = ?1, next_review_at = ?2, review_count = ?3,
                     updated_at = ?4, updated_by_device = ?5
                 WHERE id = ?6
                   AND (updated_at < ?4 OR (updated_at = ?4 AND updated_by_device < ?5))",
                params![mastery, next_review_at, review_count, ev.ts, ev.device, id],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::VocabDelete { id } => {
            legacy_cascade_delete(tx, "vocab", id, ev.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "vocab", id, ev.ts).map_err(|e| e.to_string())?;
        }
        LegacyEventBody::TranslationAdd(_) | LegacyEventBody::TranslationDelete { .. } => {}
        LegacyEventBody::CollectionCreate {
            id,
            name,
            sort_order,
        } => {
            if legacy_is_tombstoned(tx, "collection", id).map_err(|e| e.to_string())? {
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO collections
                 (id, name, sort_order, created_at, updated_at, updated_by_device)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                params![id, name, sort_order, ev.ts, ev.device],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::CollectionRename { id, name } => {
            tx.execute(
                "UPDATE collections
                 SET name = ?1, updated_at = ?2, updated_by_device = ?3
                 WHERE id = ?4
                   AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device < ?3))",
                params![name, ev.ts, ev.device, id],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::CollectionReorder { id, sort_order } => {
            tx.execute(
                "UPDATE collections
                 SET sort_order = ?1, updated_at = ?2, updated_by_device = ?3
                 WHERE id = ?4
                   AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device < ?3))",
                params![sort_order, ev.ts, ev.device, id],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::CollectionDelete { id } => {
            legacy_cascade_delete(tx, "collection", id, ev.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "collection", id, ev.ts).map_err(|e| e.to_string())?;
        }
        LegacyEventBody::CollectionBookAdd { collection, book } => {
            let key = format!("{collection}:{book}");
            if legacy_is_tombstoned(tx, "collection_book", &key).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "collection", collection).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "book", book).map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO collection_books
                 (collection_id, book_id, created_at, updated_at, updated_by_device)
                 VALUES (?1, ?2, ?3, ?3, ?4)",
                params![collection, book, ev.ts, ev.device],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::CollectionBookRemove { collection, book } => {
            let key = format!("{collection}:{book}");
            legacy_cascade_delete(tx, "collection_book", &key, ev.ts)
                .map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "collection_book", &key, ev.ts)
                .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::ChatCreate {
            id,
            book,
            title,
            model,
        } => {
            if legacy_is_tombstoned(tx, "chat", id).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "book", book).map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            if let Some((eb, emodel)) = tx
                .query_row(
                    "SELECT book_id, model FROM chats WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?
            {
                if eb != *book || emodel != *model {
                    return Err(format!("anchor mismatch replaying chat.create for {id}"));
                }
                return Ok(());
            }
            tx.execute(
                "INSERT OR IGNORE INTO chats
                 (id, book_id, title, model, pinned, metadata, created_at, updated_at, updated_by_device)
                 VALUES (?1, ?2, ?3, ?4, 0, NULL, ?5, ?5, ?6)",
                params![id, book, title, model, ev.ts, ev.device],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::ChatRename { id, title } => {
            tx.execute(
                "UPDATE chats
                 SET title = ?1, updated_at = ?2, updated_by_device = ?3
                 WHERE id = ?4
                   AND (updated_at < ?2 OR (updated_at = ?2 AND updated_by_device < ?3))",
                params![title, ev.ts, ev.device, id],
            )
            .map_err(|e| e.to_string())?;
        }
        LegacyEventBody::ChatDelete { id } => {
            legacy_cascade_delete(tx, "chat", id, ev.ts).map_err(|e| e.to_string())?;
            legacy_insert_tombstone(tx, "chat", id, ev.ts).map_err(|e| e.to_string())?;
        }
        LegacyEventBody::ChatMessageAdd(p) => {
            if legacy_is_tombstoned(tx, "chat_message", &p.id).map_err(|e| e.to_string())?
                || legacy_is_tombstoned(tx, "chat", &p.chat_id).map_err(|e| e.to_string())?
            {
                return Ok(());
            }
            if let Some((echat, erole, econtent, ectx, emeta)) = tx
                .query_row(
                    "SELECT chat_id, role, content, context, metadata FROM chat_messages WHERE id = ?1",
                    params![p.id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| e.to_string())?
            {
                if echat != p.chat_id
                    || erole != p.role
                    || econtent != p.content
                    || ectx != p.context
                    || emeta != p.metadata
                {
                    return Err(format!(
                        "anchor mismatch replaying chat.message.add for {}",
                        p.id
                    ));
                }
                return Ok(());
            }
            // Check parent chat's book tombstone if the chat exists.
            let book_id: Option<String> = tx
                .query_row(
                    "SELECT book_id FROM chats WHERE id = ?1",
                    params![p.chat_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(ref bid) = book_id {
                if legacy_is_tombstoned(tx, "book", bid).map_err(|e| e.to_string())? {
                    return Ok(());
                }
            }
            tx.execute(
                "INSERT OR IGNORE INTO chat_messages
                 (id, chat_id, role, content, context, metadata, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    p.id,
                    p.chat_id,
                    p.role,
                    p.content,
                    p.context,
                    p.metadata,
                    ev.ts,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_book_observed_fields(
    out: &mut BTreeSet<String>,
    book_id: &str,
    title: &str,
    author: &str,
    description: Option<&str>,
    genre: Option<&str>,
    status: &str,
    progress: i32,
    current_cfi: Option<&str>,
    updated_at: i64,
    device_id_hash: &str,
) {
    out.insert(compute_observed_legacy_state_hash(
        "book",
        book_id,
        "exists",
        "",
        updated_at,
        device_id_hash,
    ));
    let pos = canonical_reading_position_value(status, progress, current_cfi);
    out.insert(compute_observed_legacy_state_hash(
        "book",
        book_id,
        "reading_state",
        &pos,
        updated_at,
        device_id_hash,
    ));
    for (field, val) in [
        ("title", title),
        ("author", author),
        ("description", description.unwrap_or("")),
        ("genre", genre.unwrap_or("")),
    ] {
        out.insert(compute_observed_legacy_state_hash(
            "book",
            book_id,
            field,
            val,
            updated_at,
            device_id_hash,
        ));
    }
}

fn record_observed_from_snapshot(snap: &LegacySnapshot, out: &mut BTreeSet<String>) {
    let snap_dev_hash = hash_legacy_device_id(&snap.device).as_prefixed_str();
    let stamp_hash_for = |raw_dev: &str| -> String {
        if raw_dev == PRE_SYNC_DEVICE_SENTINEL {
            snap_dev_hash.clone()
        } else {
            hash_legacy_device_id(raw_dev).as_prefixed_str()
        }
    };

    for (id, row) in &snap.state.books {
        let dh = stamp_hash_for(&row.updated_by_device);
        record_book_observed_fields(
            out,
            id,
            &row.title,
            &row.author,
            row.description.as_deref(),
            row.genre.as_deref(),
            &row.status,
            row.progress,
            row.current_cfi.as_deref(),
            row.updated_at,
            &dh,
        );
    }
    for (id, row) in &snap.state.highlights {
        let dh = stamp_hash_for(&row.updated_by_device);
        out.insert(compute_observed_legacy_state_hash(
            "highlight",
            id,
            "exists",
            "",
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "highlight",
            id,
            "color",
            &row.color,
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "highlight",
            id,
            "note",
            row.note.as_deref().unwrap_or(""),
            row.updated_at,
            &dh,
        ));
    }
    for (id, row) in &snap.state.vocab_words {
        let dh = stamp_hash_for(&row.updated_by_device);
        let sched =
            canonical_vocab_schedule_value(&row.mastery, row.next_review_at, row.review_count);
        out.insert(compute_observed_legacy_state_hash(
            "vocab",
            id,
            "exists",
            "",
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "vocab",
            id,
            "schedule",
            &sched,
            row.updated_at,
            &dh,
        ));
    }
    for (id, row) in &snap.state.collections {
        let dh = stamp_hash_for(&row.updated_by_device);
        out.insert(compute_observed_legacy_state_hash(
            "collection",
            id,
            "exists",
            "",
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "collection",
            id,
            "name",
            &row.name,
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "collection",
            id,
            "sort_order",
            &row.sort_order.to_string(),
            row.updated_at,
            &dh,
        ));
    }
    for (id, row) in &snap.state.bookmarks {
        out.insert(compute_observed_legacy_state_hash(
            "bookmark",
            id,
            "exists",
            "",
            row.updated_at,
            &snap_dev_hash,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "bookmark",
            id,
            "label",
            row.label.as_deref().unwrap_or(""),
            row.updated_at,
            &snap_dev_hash,
        ));
    }
    for (id, row) in &snap.state.chat_messages {
        out.insert(compute_observed_legacy_state_hash(
            "chat_message",
            id,
            "exists",
            "",
            row.created_at,
            &snap_dev_hash,
        ));
    }
    for (id, row) in &snap.state.chats {
        let dh = stamp_hash_for(&row.updated_by_device);
        out.insert(compute_observed_legacy_state_hash(
            "chat",
            id,
            "exists",
            "",
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "chat",
            id,
            "title",
            &row.title,
            row.updated_at,
            &dh,
        ));
        out.insert(compute_observed_legacy_state_hash(
            "chat",
            id,
            "pinned",
            if row.pinned { "1" } else { "0" },
            row.updated_at,
            &dh,
        ));
    }
}

fn record_observed_from_event(ev: &LegacyEvent, out: &mut BTreeSet<String>) {
    let dh = hash_legacy_device_id(&ev.device).as_prefixed_str();
    match &ev.body {
        LegacyEventBody::BookImport(p) => {
            record_book_observed_fields(
                out,
                &p.id,
                &p.title,
                &p.author,
                p.description.as_deref(),
                p.genre.as_deref(),
                "unread",
                0,
                None,
                ev.ts,
                &dh,
            );
        }
        LegacyEventBody::BookProgressSet {
            book,
            progress,
            cfi,
        } => {
            out.insert(compute_observed_legacy_state_hash(
                "book",
                book,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            // Legacy `book.progress.set` omits `status`; record the reading
            // status tuple (plus unread at 0% / finished at 100%).
            out.insert(compute_observed_legacy_state_hash(
                "book",
                book,
                "reading_state",
                &canonical_reading_position_value("reading", *progress, cfi.as_deref()),
                ev.ts,
                &dh,
            ));
            if *progress == 0 {
                out.insert(compute_observed_legacy_state_hash(
                    "book",
                    book,
                    "reading_state",
                    &canonical_reading_position_value("unread", 0, cfi.as_deref()),
                    ev.ts,
                    &dh,
                ));
            }
            if *progress == 100 {
                out.insert(compute_observed_legacy_state_hash(
                    "book",
                    book,
                    "reading_state",
                    &canonical_reading_position_value("finished", 100, cfi.as_deref()),
                    ev.ts,
                    &dh,
                ));
            }
        }
        LegacyEventBody::BookStatusSet { book, status } => {
            out.insert(compute_observed_legacy_state_hash(
                "book",
                book,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "book",
                book,
                "status",
                status,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::BookMetadataSet { book, field, value } => {
            out.insert(compute_observed_legacy_state_hash(
                "book",
                book,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            let val_str = match value {
                serde_json::Value::Null => String::new(),
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => return,
            };
            out.insert(compute_observed_legacy_state_hash(
                "book",
                book,
                field,
                &val_str,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::HighlightAdd(p) => {
            out.insert(compute_observed_legacy_state_hash(
                "highlight",
                &p.id,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "highlight",
                &p.id,
                "color",
                &p.color,
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "highlight",
                &p.id,
                "note",
                p.note.as_deref().unwrap_or(""),
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::HighlightColorSet { id, color } => {
            out.insert(compute_observed_legacy_state_hash(
                "highlight",
                id,
                "color",
                color,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::HighlightNoteSet { id, note } => {
            out.insert(compute_observed_legacy_state_hash(
                "highlight",
                id,
                "note",
                note.as_deref().unwrap_or(""),
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::VocabAdd(p) => {
            out.insert(compute_observed_legacy_state_hash(
                "vocab",
                &p.id,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            let sched = canonical_vocab_schedule_value("new", None, 0);
            out.insert(compute_observed_legacy_state_hash(
                "vocab",
                &p.id,
                "schedule",
                &sched,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::VocabMasterySet {
            id,
            mastery,
            next_review_at,
            review_count,
        } => {
            let sched = canonical_vocab_schedule_value(mastery, *next_review_at, *review_count);
            out.insert(compute_observed_legacy_state_hash(
                "vocab",
                id,
                "schedule",
                &sched,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::CollectionCreate { id, name, sort_order } => {
            out.insert(compute_observed_legacy_state_hash(
                "collection",
                id,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "collection",
                id,
                "name",
                name,
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "collection",
                id,
                "sort_order",
                &sort_order.to_string(),
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::CollectionRename { id, name } => {
            out.insert(compute_observed_legacy_state_hash(
                "collection",
                id,
                "name",
                name,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::CollectionReorder { id, sort_order } => {
            out.insert(compute_observed_legacy_state_hash(
                "collection",
                id,
                "sort_order",
                &sort_order.to_string(),
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::ChatCreate { id, title, .. } => {
            out.insert(compute_observed_legacy_state_hash(
                "chat",
                id,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "chat",
                id,
                "title",
                title,
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::BookmarkAdd(p) => {
            out.insert(compute_observed_legacy_state_hash(
                "bookmark",
                &p.id,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
            out.insert(compute_observed_legacy_state_hash(
                "bookmark",
                &p.id,
                "label",
                p.label.as_deref().unwrap_or(""),
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::ChatMessageAdd(p) => {
            out.insert(compute_observed_legacy_state_hash(
                "chat_message",
                &p.id,
                "exists",
                "",
                ev.ts,
                &dh,
            ));
        }
        LegacyEventBody::ChatRename { id, title } => {
            out.insert(compute_observed_legacy_state_hash(
                "chat",
                id,
                "title",
                title,
                ev.ts,
                &dh,
            ));
        }
        _ => {}
    }
}

fn record_post_event_book_state(
    tx: &Transaction<'_>,
    ev: &LegacyEvent,
    out: &mut BTreeSet<String>,
) -> RecoveryResult<()> {
    let book_id = match &ev.body {
        LegacyEventBody::BookProgressSet { book, .. }
        | LegacyEventBody::BookStatusSet { book, .. } => book.as_str(),
        _ => return Ok(()),
    };
    let row: Option<(String, i32, Option<String>)> = tx
        .query_row(
            "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
            params![book_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((status, progress, cfi)) = row {
        let dh = hash_legacy_device_id(&ev.device).as_prefixed_str();
        out.insert(compute_observed_legacy_state_hash(
            "book",
            book_id,
            "reading_state",
            &canonical_reading_position_value(&status, progress, cfi.as_deref()),
            ev.ts,
            &dh,
        ));
    }
    Ok(())
}
