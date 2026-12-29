//! Reader session basis, conflict inspection/resolution, deletion survival
//! actions, and independent book/cover availability queries (#370 M5c).
//!
//! Guarantees:
//! - Targeted by entity IDs only (no wide scans or provider I/O on UI thread).
//! - Opaque version tokens and deterministic SHA-256 `state_token`s; raw writer
//!   UUIDs, filesystem paths, and private content never appear in IPC DTOs,
//!   notifications, or logs.
//! - Atomic stale-choice checks inside the same `BEGIN IMMEDIATE` transaction
//!   as every resolution, Keep, and re-delete action (catching both new writers
//!   and newer counters from known writers, plus descendant changes).
//! - Open reading sessions preserve their own causal basis across arriving
//!   remote edits so genuine turns never supersede unseen alternatives or fail
//!   during conflicts, while unchanged layout/restore callbacks are suppressed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use base64::Engine;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::host::Core;
use crate::sync::capture::{
    carried_coverage, normalize_reading_position, parse_reading_status, with_synced_tx,
    SyncTxContext,
};
use crate::sync::format::{LibraryId, ObjectKey, Sha256Digest};
use crate::sync::identity::load_local_state_opt_on;
use crate::sync::merge::{
    author_keep, AuthoringPair, BookRecord, BookmarkRecord, ChatMessageRecord, ChatRecord,
    CollectionMembershipRecord, CollectionRecord, DeletionSurvival, EntityRef, FieldCandidate,
    HighlightRecord, ReadingPosition, ReadingSession, ReadingStateRecord, ReadingStatus,
    SurvivalCause, SyncDomain, VocabWordRecord, WriterId,
};
use crate::sync::publish::{
    load_active_destination_on, verify_blob_file_streaming, DestinationKey, DestinationStatus,
};
use crate::sync::reconcile::{
    unlink_deleted_book_files_after_commit, AffectedIds, AssetKind, DownloadStatus,
};
use crate::sync::worker::{AffectedIdsEventPayload, WorkerState, SYNC_LIBRARY_UPDATED_EVENT};

const VERSION_TOKEN_PREFIX: &str = "v1.";

/// In-memory reading session owned by `Core` for an open reader window.
#[derive(Debug, Clone)]
pub struct OpenReadingSession {
    pub session_id: String,
    pub book_id: String,
    pub session: ReadingSession,
}

// -----------------------------------------------------------------------------
// Opaque Version Token & State Token Helpers
// -----------------------------------------------------------------------------

pub(crate) fn encode_author_token(pair: AuthoringPair) -> String {
    let mut bytes = [0u8; 24];
    bytes[..16].copy_from_slice(pair.writer.as_bytes());
    bytes[16..24].copy_from_slice(&pair.counter.to_be_bytes());
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    format!("{VERSION_TOKEN_PREFIX}{encoded}")
}

pub(crate) fn decode_author_token(token: &str) -> AppResult<AuthoringPair> {
    let Some(rest) = token.strip_prefix(VERSION_TOKEN_PREFIX) else {
        return Err(AppError::Other("invalid sync version token".into()));
    };
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(rest)
        .map_err(|_| AppError::Other("invalid sync version token".into()))?;
    if raw.len() != 24 {
        return Err(AppError::Other("invalid sync version token length".into()));
    }
    let mut uuid_bytes = [0u8; 16];
    uuid_bytes.copy_from_slice(&raw[..16]);
    let mut counter_bytes = [0u8; 8];
    counter_bytes.copy_from_slice(&raw[16..24]);
    let writer = WriterId::from_uuid(Uuid::from_bytes(uuid_bytes));
    let counter = u64::from_be_bytes(counter_bytes);
    AuthoringPair::new(writer, counter)
        .map_err(|_| AppError::Other("invalid sync version token counter".into()))
}

fn decode_author_tokens(tokens: &[String]) -> AppResult<Vec<AuthoringPair>> {
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        out.push(decode_author_token(tok)?);
    }
    Ok(out)
}

fn sha256_hex_from_json<T: Serialize>(domain_tag: &str, value: &T) -> AppResult<String> {
    let json = serde_json::to_vec(value)
        .map_err(|e| AppError::Other(format!("state_token encode: {e}")))?;
    let mut payload = Vec::with_capacity(domain_tag.len() + 1 + json.len());
    payload.extend_from_slice(domain_tag.as_bytes());
    payload.push(b':');
    payload.extend_from_slice(&json);
    let digest = Sha256Digest::from_bytes(&payload);
    Ok(format!("st1.{}", digest.hex()))
}

pub(crate) fn emit_affected_ids(core: &Core, affected: &AffectedIds) {
    if affected.is_empty() {
        return;
    }
    let payload = AffectedIdsEventPayload::from(affected);
    core.host.emit_json(SYNC_LIBRARY_UPDATED_EVENT, &payload);
}

pub(crate) fn emit_single_book_affected(core: &Core, book_id: &str) {
    let mut affected = AffectedIds::default();
    affected.book_ids.insert(book_id.to_string());
    emit_affected_ids(core, &affected);
}

// -----------------------------------------------------------------------------
// IPC DTOs (strictly redacted: zero raw writer UUIDs, paths, or secrets)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadingPositionView {
    pub status: String,
    pub progress: u8,
    pub locator: Option<String>,
}

impl From<&ReadingPosition> for ReadingPositionView {
    fn from(pos: &ReadingPosition) -> Self {
        Self {
            status: pos.status.as_str().to_string(),
            progress: pos.progress,
            locator: pos.locator.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadingPositionOptionView {
    pub status: String,
    pub progress: u8,
    pub locator: Option<String>,
    pub version_tokens: Vec<String>,
    pub is_projected: bool,
    pub is_current_session: bool,
    /// `"this_device"` | `"other_device"` | `"unknown"`
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadingPositionsStateView {
    pub book_id: String,
    pub state_token: String,
    pub has_conflict: bool,
    pub all_version_tokens: Vec<String>,
    pub options: Vec<ReadingPositionOptionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveReadingPositionResult {
    /// `"resolved"` | `"stale"` | `"not_found"`
    pub status: String,
    pub position: Option<ReadingPositionView>,
    pub positions: Option<ReadingPositionsStateView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteVariantView {
    pub value: Option<String>,
    pub version_tokens: Vec<String>,
    /// `"this_device"` | `"other_device"` | `"unknown"`
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightSyncStateView {
    pub highlight_id: String,
    pub book_id: String,
    pub note_state_token: String,
    pub delete_state_token: String,
    pub has_note_conflict: bool,
    pub note_variants: Vec<NoteVariantView>,
    pub all_note_version_tokens: Vec<String>,
    pub color: Option<String>,
    pub survival: Option<EntitySurvivalView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveHighlightNoteResult {
    /// `"resolved"` | `"stale"` | `"not_found"`
    pub status: String,
    pub note: Option<String>,
    pub highlight_state: Option<HighlightSyncStateView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurvivalCauseView {
    /// `"concurrent_keep"` | `"concurrent_field_edit"` | `"concurrent_review"` | `"surviving_descendant"`
    pub kind: String,
    pub field: Option<String>,
    pub descendant_kind: Option<String>,
    pub descendant_id: Option<String>,
    pub review_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntitySurvivalView {
    pub entity_kind: String,
    pub entity_id: String,
    pub book_id: Option<String>,
    pub state_token: String,
    pub deletion_version_tokens: Vec<String>,
    pub causes: Vec<SurvivalCauseView>,
    pub highlight_count: usize,
    pub bookmark_count: usize,
    pub vocab_count: usize,
    pub chat_count: usize,
    pub collection_membership_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntitySurvivalActionResult {
    /// `"kept"` | `"deleted"` | `"stale"` | `"not_found"`
    pub status: String,
    pub survival: Option<EntitySurvivalView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookSyncStateView {
    pub book_id: String,
    /// `"ready"` | `"downloading"` | `"failed"` | `"offline"` | `"low_space"` | `"disconnected"` | `"missing_local"`
    pub book_availability: String,
    /// `"ready"` | `"downloading"` | `"failed"` | `"missing"` | `"none"`
    pub cover_availability: String,
    pub error_code: Option<String>,
    pub position_variant_count: usize,
    pub has_position_conflict: bool,
    pub survival: Option<EntitySurvivalView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookDeleteStateView {
    pub book_id: String,
    pub delete_state_token: String,
    pub survival: Option<EntitySurvivalView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenReadingSessionResult {
    pub opened: bool,
    pub session_id: Option<String>,
    pub book_availability: String,
    pub cover_availability: String,
    pub error_code: Option<String>,
    pub position: Option<ReadingPositionView>,
    pub positions: Option<ReadingPositionsStateView>,
    pub survival: Option<EntitySurvivalView>,
}

// -----------------------------------------------------------------------------
// Error Code & Origin Classification
// -----------------------------------------------------------------------------

fn classify_download_error_code(err_lower: &str) -> &'static str {
    if err_lower.contains("low_disk_space") || err_lower.contains("enospc") {
        "low_disk_space"
    } else if err_lower.contains("offline") {
        "offline"
    } else if err_lower.contains("quota") {
        "quota_exceeded"
    } else if err_lower.contains("digest")
        || err_lower.contains("corrupt")
        || err_lower.contains("verify")
        || err_lower.contains("length")
        || err_lower.contains("sqlite")
        || err_lower.contains("invalid")
    {
        "verification_failed"
    } else if err_lower.contains("placeholder") || err_lower.contains("unavailable") {
        "unavailable"
    } else {
        "retry_required"
    }
}

fn classify_origin(authors: &[AuthoringPair], local_writer: Option<WriterId>) -> String {
    let Some(local) = local_writer else {
        return "unknown".to_string();
    };
    if authors.is_empty() {
        return "unknown".to_string();
    }
    let has_local = authors.iter().any(|a| a.writer == local);
    let has_remote = authors.iter().any(|a| a.writer != local);
    match (has_local, has_remote) {
        (true, false) => "this_device".to_string(),
        (false, true) => "other_device".to_string(),
        _ => "unknown".to_string(),
    }
}

fn convert_survival_causes(causes: &[SurvivalCause]) -> Vec<SurvivalCauseView> {
    causes
        .iter()
        .map(|c| match c {
            SurvivalCause::ConcurrentKeep { .. } => SurvivalCauseView {
                kind: "concurrent_keep".to_string(),
                field: None,
                descendant_kind: None,
                descendant_id: None,
                review_count: None,
            },
            SurvivalCause::ConcurrentFieldEdit { field, .. } => SurvivalCauseView {
                kind: "concurrent_field_edit".to_string(),
                field: Some(field.clone()),
                descendant_kind: None,
                descendant_id: None,
                review_count: None,
            },
            SurvivalCause::ConcurrentReview { count, .. } => SurvivalCauseView {
                kind: "concurrent_review".to_string(),
                field: None,
                descendant_kind: None,
                descendant_id: None,
                review_count: Some(*count),
            },
            SurvivalCause::SurvivingDescendant { entity } => {
                let (dk, did) = match entity {
                    EntityRef::Highlight { id } => ("highlight", id.clone()),
                    EntityRef::Bookmark { id } => ("bookmark", id.clone()),
                    EntityRef::VocabWord { id } => ("vocab_word", id.clone()),
                    EntityRef::Chat { id } => ("chat", id.clone()),
                    EntityRef::ChatMessage { id } => ("chat_message", id.clone()),
                    EntityRef::CollectionMembership {
                        collection_id,
                        book_id,
                    } => (
                        "collection_membership",
                        format!("{collection_id}:{book_id}"),
                    ),
                    EntityRef::Book { id } => ("book", id.clone()),
                    EntityRef::ReadingState { book_id } => ("reading_state", book_id.clone()),
                    EntityRef::Collection { id } => ("collection", id.clone()),
                };
                SurvivalCauseView {
                    kind: "surviving_descendant".to_string(),
                    field: None,
                    descendant_kind: Some(dk.to_string()),
                    descendant_id: Some(did),
                    review_count: None,
                }
            }
        })
        .collect()
}

// -----------------------------------------------------------------------------
// Fast & Strict Local File Availability Checks
// -----------------------------------------------------------------------------

fn has_sync_tables(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_books')",
        [],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn has_download_queue_table(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_download_queue')",
        [],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct QueueEntryLite {
    status: DownloadStatus,
    last_error: Option<String>,
}

fn load_queue_entry_for_book(
    conn: &rusqlite::Connection,
    dest: Option<&DestinationKey>,
    book_id: &str,
    asset_kind: AssetKind,
) -> Option<QueueEntryLite> {
    let dest = dest?;
    if !has_download_queue_table(conn) {
        return None;
    }
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, last_error
             FROM sync_download_queue
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND book_id = ?4 AND asset_kind = ?5",
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                book_id,
                asset_kind.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    let (status_raw, last_error) = row?;
    let status = DownloadStatus::parse(&status_raw).ok()?;
    Some(QueueEntryLite { status, last_error })
}

fn check_regular_file_fast(abs_path: &Path, expected_len: Option<u64>) -> (bool, bool) {
    let Ok(meta) = fs::symlink_metadata(abs_path) else {
        return (false, false);
    };
    if meta.file_type().is_symlink() {
        return (false, true);
    }
    if !meta.file_type().is_file() {
        return (false, true);
    }
    if let Some(exp) = expected_len {
        if meta.len() != exp {
            return (false, true);
        }
    }
    (true, false)
}

/// Fast local availability check for `books.available` (used by `list_books`
/// and `get_book`) that avoids full multi-MB SHA-256 hashing during scrolling
/// while honoring synced `file_ref.byte_length`, symlink refusal, and pending/
/// failed `sync_download_queue` rows.
pub(crate) fn is_book_file_fast_available(db: &Db, book_id: &str, abs_file_path: &Path) -> bool {
    let conn = db.reader();
    if !has_sync_tables(&conn) {
        let (ok, _) = check_regular_file_fast(abs_file_path, None);
        return ok;
    }
    let sync_rec: Option<BookRecord> = conn
        .query_row(
            "SELECT record_json FROM sync_books WHERE id = ?1",
            params![book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let Some(rec) = sync_rec else {
        let (ok, _) = check_regular_file_fast(abs_file_path, None);
        return ok;
    };

    let active_dest = load_active_destination_on(&conn)
        .ok()
        .flatten()
        .filter(|d| d.status == DestinationStatus::Active)
        .map(|d| d.destination);
    if load_queue_entry_for_book(&conn, active_dest.as_ref(), book_id, AssetKind::BookFile)
        .is_some()
    {
        return false;
    }
    let (ok, _) = check_regular_file_fast(abs_file_path, Some(rec.file_ref.byte_length));
    ok
}

fn check_cover_ready_fast(
    db: &Db,
    has_cover_data: bool,
    cover_path: Option<&str>,
) -> bool {
    if has_cover_data {
        return true;
    }
    if let Some(cp) = cover_path {
        if !cp.is_empty() && cp != "none" {
            let abs = db.resolve_path(cp);
            if let Ok(meta) = fs::symlink_metadata(&abs) {
                if meta.file_type().is_file() && !meta.file_type().is_symlink() && meta.len() > 0 {
                    return true;
                }
            }
        }
    }
    false
}

struct AvailabilityEval {
    book_availability: String,
    cover_availability: String,
    error_code: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn classify_book_and_cover_availability(
    db: &Db,
    conn: &rusqlite::Connection,
    book_id: &str,
    file_path: &str,
    has_cover_data: bool,
    cover_path: Option<&str>,
    sync_book: Option<&BookRecord>,
    active_dest: Option<&DestinationKey>,
    controls_enabled: bool,
    worker_state: WorkerState,
    worker_err: Option<&str>,
    strict_verify_result: Option<Result<(), &'static str>>,
) -> AvailabilityEval {
    let abs_file = db.resolve_path(file_path);
    let book_queue = load_queue_entry_for_book(conn, active_dest, book_id, AssetKind::BookFile);
    let cover_queue = load_queue_entry_for_book(conn, active_dest, book_id, AssetKind::Cover);

    // 1. Cover availability (always independent of book file availability).
    let cover_availability = if check_cover_ready_fast(db, has_cover_data, cover_path) {
        "ready".to_string()
    } else if sync_book.and_then(|b| b.cover_ref.as_ref()).is_none() {
        "none".to_string()
    } else if !controls_enabled {
        // Sync controls are disabled in this build (e.g., returning from a linked
        // Nightly to a sync-locked stable build): never spin "downloading" forever.
        "missing".to_string()
    } else if let Some(ref cq) = cover_queue {
        match cq.status {
            DownloadStatus::Pending | DownloadStatus::InProgress => "downloading".to_string(),
            DownloadStatus::Failed => "failed".to_string(),
            DownloadStatus::Cancelled => "missing".to_string(),
        }
    } else if active_dest.is_some()
        && !matches!(
            worker_state,
            WorkerState::PausedAccountMismatch
                | WorkerState::PausedUnsupported
                | WorkerState::AmbiguousSiblings
                | WorkerState::Disconnected
        )
    {
        "downloading".to_string()
    } else {
        "missing".to_string()
    };

    // 2. Book availability.
    let (file_ok, file_corrupt_or_wrong_len) = match strict_verify_result {
        Some(Ok(())) => (true, false),
        Some(Err("missing")) => (false, false),
        Some(Err(_)) => (false, true),
        None => check_regular_file_fast(&abs_file, sync_book.map(|b| b.file_ref.byte_length)),
    };

    // A locally verified book with no active replacement queue item is ALWAYS
    // ready for offline reading regardless of sync/network/low-space/disconnect.
    // On a sync-disabled build (e.g. a same-schema stable build opening a
    // library that was linked in Nightly), no worker exists to clear a retained
    // download row left behind after an interrupted atomic rename before SQLite
    // commit, so honor a strict SHA-256 verification hit while keeping the fast
    // length-only check conservative and preserving the queue row.
    if file_ok
        && (book_queue.is_none()
            || (!controls_enabled && matches!(strict_verify_result, Some(Ok(())))))
    {
        return AvailabilityEval {
            book_availability: "ready".to_string(),
            cover_availability,
            error_code: None,
        };
    }

    // Corrupt local bytes must NEVER be opened or treated as deleted.
    if file_corrupt_or_wrong_len {
        if controls_enabled {
            if let Some(ref bq) = book_queue {
                if matches!(bq.status, DownloadStatus::Pending | DownloadStatus::InProgress) {
                    if worker_err == Some("low_disk_space") {
                        return AvailabilityEval {
                            book_availability: "low_space".to_string(),
                            cover_availability,
                            error_code: Some("low_disk_space".to_string()),
                        };
                    }
                    if worker_err == Some("offline") {
                        return AvailabilityEval {
                            book_availability: "offline".to_string(),
                            cover_availability,
                            error_code: Some("offline".to_string()),
                        };
                    }
                    return AvailabilityEval {
                        book_availability: "downloading".to_string(),
                        cover_availability,
                        error_code: None,
                    };
                }
            }
        }
        return AvailabilityEval {
            book_availability: "failed".to_string(),
            cover_availability,
            error_code: Some("verification_failed".to_string()),
        };
    }

    // File is not verified locally. Classify waiting/failure state cleanly.
    if sync_book.is_none() {
        return AvailabilityEval {
            book_availability: "missing_local".to_string(),
            cover_availability,
            error_code: None,
        };
    }

    if active_dest.is_none() || !controls_enabled {
        return AvailabilityEval {
            book_availability: "disconnected".to_string(),
            cover_availability,
            error_code: None,
        };
    }

    if let Some(ref bq) = book_queue {
        match bq.status {
            DownloadStatus::Failed => {
                let code = bq
                    .last_error
                    .as_deref()
                    .map(|e| classify_download_error_code(&e.to_ascii_lowercase()))
                    .unwrap_or("retry_required");
                let avail = match code {
                    "low_disk_space" => "low_space",
                    "offline" => "offline",
                    _ => "failed",
                };
                return AvailabilityEval {
                    book_availability: avail.to_string(),
                    cover_availability,
                    error_code: Some(code.to_string()),
                };
            }
            DownloadStatus::Cancelled => {
                return AvailabilityEval {
                    book_availability: "disconnected".to_string(),
                    cover_availability,
                    error_code: None,
                };
            }
            DownloadStatus::Pending | DownloadStatus::InProgress => {
                if worker_err == Some("low_disk_space") {
                    return AvailabilityEval {
                        book_availability: "low_space".to_string(),
                        cover_availability,
                        error_code: Some("low_disk_space".to_string()),
                    };
                }
                if worker_err == Some("offline") {
                    return AvailabilityEval {
                        book_availability: "offline".to_string(),
                        cover_availability,
                        error_code: Some("offline".to_string()),
                    };
                }
                if matches!(
                    worker_state,
                    WorkerState::PausedAccountMismatch
                        | WorkerState::PausedUnsupported
                        | WorkerState::AmbiguousSiblings
                        | WorkerState::Disconnected
                ) {
                    return AvailabilityEval {
                        book_availability: "disconnected".to_string(),
                        cover_availability,
                        error_code: worker_err.map(str::to_string),
                    };
                }
                return AvailabilityEval {
                    book_availability: "downloading".to_string(),
                    cover_availability,
                    error_code: None,
                };
            }
        }
    }

    // Active destination, file missing, no queue row yet (e.g. pending repair).
    if worker_err == Some("low_disk_space") {
        AvailabilityEval {
            book_availability: "low_space".to_string(),
            cover_availability,
            error_code: Some("low_disk_space".to_string()),
        }
    } else if worker_err == Some("offline") {
        AvailabilityEval {
            book_availability: "offline".to_string(),
            cover_availability,
            error_code: Some("offline".to_string()),
        }
    } else if matches!(
        worker_state,
        WorkerState::PausedAccountMismatch
            | WorkerState::PausedUnsupported
            | WorkerState::AmbiguousSiblings
            | WorkerState::Disconnected
    ) {
        AvailabilityEval {
            book_availability: "disconnected".to_string(),
            cover_availability,
            error_code: worker_err.map(str::to_string),
        }
    } else {
        AvailabilityEval {
            book_availability: "downloading".to_string(),
            cover_availability,
            error_code: None,
        }
    }
}

// -----------------------------------------------------------------------------
// Targeted Entity Liveness, Survival & State Token Computation (No Wide Scans)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct BookSurvivalFingerprint<'a> {
    book: &'a BookRecord,
    reading_state: Option<&'a ReadingStateRecord>,
    highlights: Vec<&'a HighlightRecord>,
    bookmarks: Vec<&'a BookmarkRecord>,
    vocab_words: Vec<&'a VocabWordRecord>,
    chats: Vec<&'a ChatRecord>,
    chat_messages: Vec<&'a ChatMessageRecord>,
    memberships: Vec<&'a CollectionMembershipRecord>,
}

struct BookSurvivalEval {
    alive: bool,
    survival: Option<DeletionSurvival>,
    state_token: String,
    highlight_count: usize,
    bookmark_count: usize,
    vocab_count: usize,
    chat_count: usize,
    collection_membership_count: usize,
}

fn evaluate_book_survival_on(
    conn: &rusqlite::Connection,
    book_id: &str,
) -> AppResult<Option<BookSurvivalEval>> {
    if !has_sync_tables(conn) {
        return Ok(None);
    }
    let Some(raw_book): Option<String> = conn
        .query_row(
            "SELECT record_json FROM sync_books WHERE id = ?1",
            params![book_id],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let book: BookRecord = serde_json::from_str(&raw_book)
        .map_err(|e| AppError::Other(format!("parse sync_books: {e}")))?;

    let reading_state: Option<ReadingStateRecord> = conn
        .query_row(
            "SELECT record_json FROM sync_reading_states WHERE book_id = ?1",
            params![book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| {
            serde_json::from_str(&raw)
                .map_err(|e| AppError::Other(format!("parse sync_reading_states: {e}")))
        })
        .transpose()?;

    let highlights: Vec<HighlightRecord> = {
        let mut stmt = conn.prepare(
            "SELECT record_json FROM sync_highlights WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let raws = stmt
            .query_map(params![book_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter()
            .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?
    };

    let bookmarks: Vec<BookmarkRecord> = {
        let mut stmt = conn.prepare(
            "SELECT record_json FROM sync_bookmarks WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let raws = stmt
            .query_map(params![book_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter()
            .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?
    };

    let vocab_words: Vec<VocabWordRecord> = {
        let mut stmt = conn.prepare(
            "SELECT record_json FROM sync_vocab_words WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let raws = stmt
            .query_map(params![book_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter()
            .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?
    };

    let chats: Vec<ChatRecord> = {
        let mut stmt =
            conn.prepare("SELECT record_json FROM sync_chats WHERE book_id = ?1 ORDER BY id ASC")?;
        let raws = stmt
            .query_map(params![book_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter()
            .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?
    };

    let mut chat_messages: Vec<ChatMessageRecord> = Vec::new();
    let mut alive_msgs_by_chat: BTreeMap<String, usize> = BTreeMap::new();
    for chat in &chats {
        let mut stmt = conn.prepare(
            "SELECT record_json FROM sync_chat_messages WHERE chat_id = ?1 ORDER BY id ASC",
        )?;
        let raws = stmt
            .query_map(params![chat.id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for raw in raws {
            let msg: ChatMessageRecord =
                serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
            if msg.evaluate_intrinsic().is_intrinsically_alive() {
                *alive_msgs_by_chat.entry(chat.id.clone()).or_default() += 1;
            }
            chat_messages.push(msg);
        }
    }
    chat_messages.sort_by(|a, b| a.id.cmp(&b.id));

    let memberships: Vec<CollectionMembershipRecord> = {
        let mut stmt = conn.prepare(
            "SELECT record_json FROM sync_collection_memberships
             WHERE book_id = ?1 ORDER BY collection_id ASC",
        )?;
        let raws = stmt
            .query_map(params![book_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        raws.into_iter()
            .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?
    };

    let mut descendants: Vec<EntityRef> = Vec::new();
    let mut highlight_count = 0usize;
    for hl in &highlights {
        if hl.evaluate_intrinsic().is_intrinsically_alive() {
            highlight_count += 1;
            descendants.push(EntityRef::Highlight { id: hl.id.clone() });
        }
    }
    let mut bookmark_count = 0usize;
    for bm in &bookmarks {
        if bm.evaluate_intrinsic().is_intrinsically_alive() {
            bookmark_count += 1;
            descendants.push(EntityRef::Bookmark { id: bm.id.clone() });
        }
    }
    let mut vocab_count = 0usize;
    for vw in &vocab_words {
        if vw.evaluate_intrinsic().is_intrinsically_alive() {
            vocab_count += 1;
            descendants.push(EntityRef::VocabWord { id: vw.id.clone() });
        }
    }
    let mut chat_count = 0usize;
    for chat in &chats {
        let has_alive_msgs = alive_msgs_by_chat.get(&chat.id).copied().unwrap_or(0) > 0;
        if chat.evaluate_intrinsic().is_intrinsically_alive() || has_alive_msgs {
            chat_count += 1;
            descendants.push(EntityRef::Chat {
                id: chat.id.clone(),
            });
        }
    }
    let mut collection_membership_count = 0usize;
    for m in &memberships {
        if m.is_present() {
            collection_membership_count += 1;
            descendants.push(EntityRef::CollectionMembership {
                collection_id: m.collection_id.clone(),
                book_id: m.book_id.clone(),
            });
        }
    }

    let eval = book.evaluate_intrinsic(reading_state.as_ref());
    let alive = eval.is_intrinsically_alive() || !descendants.is_empty();
    let survival = if alive {
        eval.into_survival(&descendants)
    } else {
        None
    };

    let fp = BookSurvivalFingerprint {
        book: &book,
        reading_state: reading_state.as_ref(),
        highlights: highlights.iter().collect(),
        bookmarks: bookmarks.iter().collect(),
        vocab_words: vocab_words.iter().collect(),
        chats: chats.iter().collect(),
        chat_messages: chat_messages.iter().collect(),
        memberships: memberships.iter().collect(),
    };
    let state_token = sha256_hex_from_json("book_survival", &fp)?;

    Ok(Some(BookSurvivalEval {
        alive,
        survival,
        state_token,
        highlight_count,
        bookmark_count,
        vocab_count,
        chat_count,
        collection_membership_count,
    }))
}

fn book_survival_to_view(book_id: &str, eval: &BookSurvivalEval) -> Option<EntitySurvivalView> {
    let survival = eval.survival.as_ref()?;
    Some(EntitySurvivalView {
        entity_kind: "book".to_string(),
        entity_id: book_id.to_string(),
        book_id: Some(book_id.to_string()),
        state_token: eval.state_token.clone(),
        deletion_version_tokens: survival
            .deletion_authors
            .iter()
            .copied()
            .map(encode_author_token)
            .collect(),
        causes: convert_survival_causes(&survival.causes),
        highlight_count: eval.highlight_count,
        bookmark_count: eval.bookmark_count,
        vocab_count: eval.vocab_count,
        chat_count: eval.chat_count,
        collection_membership_count: eval.collection_membership_count,
    })
}

struct SimpleSurvivalEval {
    alive: bool,
    book_id: Option<String>,
    survival: Option<DeletionSurvival>,
    state_token: String,
    collection_membership_count: usize,
    chat_message_count: usize,
}

fn evaluate_entity_survival_on(
    conn: &rusqlite::Connection,
    entity_kind: &str,
    entity_id: &str,
) -> AppResult<Option<SimpleSurvivalEval>> {
    if !has_sync_tables(conn) {
        return Ok(None);
    }
    match entity_kind {
        "highlight" => {
            let Some(raw): Option<String> = conn
                .query_row(
                    "SELECT record_json FROM sync_highlights WHERE id = ?1",
                    params![entity_id],
                    |r| r.get(0),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let rec: HighlightRecord =
                serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
            let eval = rec.evaluate_intrinsic();
            let alive = eval.is_intrinsically_alive();
            let survival = if alive { eval.into_survival(&[]) } else { None };
            let state_token = sha256_hex_from_json("highlight_survival", &rec)?;
            Ok(Some(SimpleSurvivalEval {
                alive,
                book_id: Some(rec.book_id),
                survival,
                state_token,
                collection_membership_count: 0,
                chat_message_count: 0,
            }))
        }
        "bookmark" => {
            let Some(raw): Option<String> = conn
                .query_row(
                    "SELECT record_json FROM sync_bookmarks WHERE id = ?1",
                    params![entity_id],
                    |r| r.get(0),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let rec: BookmarkRecord =
                serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
            let eval = rec.evaluate_intrinsic();
            let alive = eval.is_intrinsically_alive();
            let survival = if alive { eval.into_survival(&[]) } else { None };
            let state_token = sha256_hex_from_json("bookmark_survival", &rec)?;
            Ok(Some(SimpleSurvivalEval {
                alive,
                book_id: Some(rec.book_id),
                survival,
                state_token,
                collection_membership_count: 0,
                chat_message_count: 0,
            }))
        }
        "vocab_word" => {
            let Some(raw): Option<String> = conn
                .query_row(
                    "SELECT record_json FROM sync_vocab_words WHERE id = ?1",
                    params![entity_id],
                    |r| r.get(0),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let rec: VocabWordRecord =
                serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
            let eval = rec.evaluate_intrinsic();
            let alive = eval.is_intrinsically_alive();
            let survival = if alive { eval.into_survival(&[]) } else { None };
            let state_token = sha256_hex_from_json("vocab_survival", &rec)?;
            Ok(Some(SimpleSurvivalEval {
                alive,
                book_id: Some(rec.book_id),
                survival,
                state_token,
                collection_membership_count: 0,
                chat_message_count: 0,
            }))
        }
        "collection" => {
            let Some(raw): Option<String> = conn
                .query_row(
                    "SELECT record_json FROM sync_collections WHERE id = ?1",
                    params![entity_id],
                    |r| r.get(0),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let rec: CollectionRecord =
                serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
            let memberships: Vec<CollectionMembershipRecord> = {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM sync_collection_memberships
                     WHERE collection_id = ?1 ORDER BY book_id ASC",
                )?;
                let raws = stmt
                    .query_map(params![entity_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                raws.into_iter()
                    .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
                    .collect::<AppResult<Vec<_>>>()?
            };
            let mut descendants = Vec::new();
            for m in &memberships {
                if m.is_present() {
                    descendants.push(EntityRef::CollectionMembership {
                        collection_id: m.collection_id.clone(),
                        book_id: m.book_id.clone(),
                    });
                }
            }
            let eval = rec.evaluate_intrinsic();
            let alive = eval.is_intrinsically_alive() || !descendants.is_empty();
            let survival = if alive {
                eval.into_survival(&descendants)
            } else {
                None
            };
            let state_token =
                sha256_hex_from_json("collection_survival", &(&rec, &memberships))?;
            Ok(Some(SimpleSurvivalEval {
                alive,
                book_id: None,
                survival,
                state_token,
                collection_membership_count: descendants.len(),
                chat_message_count: 0,
            }))
        }
        "chat" => {
            let Some(raw): Option<String> = conn
                .query_row(
                    "SELECT record_json FROM sync_chats WHERE id = ?1",
                    params![entity_id],
                    |r| r.get(0),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let rec: ChatRecord =
                serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
            let msgs: Vec<ChatMessageRecord> = {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM sync_chat_messages WHERE chat_id = ?1 ORDER BY id ASC",
                )?;
                let raws = stmt
                    .query_map(params![entity_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                raws.into_iter()
                    .map(|r| serde_json::from_str(&r).map_err(|e| AppError::Other(e.to_string())))
                    .collect::<AppResult<Vec<_>>>()?
            };
            let mut descendants = Vec::new();
            for m in &msgs {
                if m.evaluate_intrinsic().is_intrinsically_alive() {
                    descendants.push(EntityRef::ChatMessage { id: m.id.clone() });
                }
            }
            let eval = rec.evaluate_intrinsic();
            let alive = eval.is_intrinsically_alive() || !descendants.is_empty();
            let survival = if alive {
                eval.into_survival(&descendants)
            } else {
                None
            };
            let state_token = sha256_hex_from_json("chat_survival", &(&rec, &msgs))?;
            Ok(Some(SimpleSurvivalEval {
                alive,
                book_id: Some(rec.book_id),
                survival,
                state_token,
                collection_membership_count: 0,
                chat_message_count: descendants.len(),
            }))
        }
        other => Err(AppError::Other(format!(
            "unsupported entity_kind for survival review: {other}"
        ))),
    }
}

fn sync_record_has_active_deletion(
    lifecycle: &super::merge::FieldRegister<super::merge::LifecycleState>,
) -> bool {
    lifecycle.candidates().iter().any(|c| c.value.is_deleted())
}

fn build_entity_survival_view_on(
    conn: &rusqlite::Connection,
    entity_kind: &str,
    entity_id: &str,
) -> AppResult<Option<EntitySurvivalView>> {
    if !has_sync_tables(conn) {
        return Ok(None);
    }
    if entity_kind == "book" {
        let Some(raw_book): Option<String> = conn
            .query_row(
                "SELECT record_json FROM sync_books WHERE id = ?1",
                params![entity_id],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let book: BookRecord = serde_json::from_str(&raw_book)
            .map_err(|e| AppError::Other(format!("parse sync_books: {e}")))?;
        if !sync_record_has_active_deletion(&book.lifecycle) {
            return Ok(None);
        }
        let Some(eval) = evaluate_book_survival_on(conn, entity_id)? else {
            return Ok(None);
        };
        return Ok(book_survival_to_view(entity_id, &eval));
    }
    if entity_kind == "collection" {
        let Some(raw): Option<String> = conn
            .query_row(
                "SELECT record_json FROM sync_collections WHERE id = ?1",
                params![entity_id],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let rec: CollectionRecord =
            serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
        if !sync_record_has_active_deletion(&rec.lifecycle) {
            return Ok(None);
        }
    }
    if entity_kind == "chat" {
        let Some(raw): Option<String> = conn
            .query_row(
                "SELECT record_json FROM sync_chats WHERE id = ?1",
                params![entity_id],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let rec: ChatRecord =
            serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string()))?;
        if !sync_record_has_active_deletion(&rec.lifecycle) {
            return Ok(None);
        }
    }
    let Some(eval) = evaluate_entity_survival_on(conn, entity_kind, entity_id)? else {
        return Ok(None);
    };
    let Some(survival) = eval.survival else {
        return Ok(None);
    };
    Ok(Some(EntitySurvivalView {
        entity_kind: entity_kind.to_string(),
        entity_id: entity_id.to_string(),
        book_id: eval.book_id,
        state_token: eval.state_token,
        deletion_version_tokens: survival
            .deletion_authors
            .iter()
            .copied()
            .map(encode_author_token)
            .collect(),
        causes: convert_survival_causes(&survival.causes),
        highlight_count: 0,
        bookmark_count: 0,
        vocab_count: 0,
        chat_count: eval.chat_message_count,
        collection_membership_count: eval.collection_membership_count,
    }))
}

/// Full causal + SQL delete fingerprint for a single book, evaluated ONLY when
/// opening or confirming book deletion (never during per-card `get_book_sync_states`).
/// For synced books, incorporates the complete `BookSurvivalFingerprint` token
/// from `evaluate_book_survival_on` so non-projected competing causal variants
/// (such as a competing highlight note that leaves projected SQL text unchanged)
/// still invalidate stale delete confirmations.
pub(crate) fn compute_book_delete_state_on(
    conn: &rusqlite::Connection,
    book_id: &str,
) -> AppResult<Option<(String, Option<EntitySurvivalView>)>> {
    #[derive(Serialize)]
    struct BookDeleteSqlScalars {
        title: String,
        author: String,
        status: String,
        progress: i32,
        current_cfi: Option<String>,
        updated_at: i64,
    }

    #[derive(Serialize)]
    struct LocalChildrenFingerprint {
        highlights: Vec<(String, String, Option<String>, i64)>,
        bookmarks: Vec<(String, Option<String>, i64)>,
        vocab_words: Vec<(String, String, String, i64)>,
        chats: Vec<(String, Option<String>, i64)>,
        chat_messages: Vec<(String, String, i64)>,
        collections: Vec<String>,
    }

    #[derive(Serialize)]
    struct BookDeleteFingerprint<'a> {
        sql_book: &'a BookDeleteSqlScalars,
        sync_causal_token: Option<&'a str>,
        local_children: Option<LocalChildrenFingerprint>,
    }

    let sql_book: Option<BookDeleteSqlScalars> = conn
        .query_row(
            "SELECT title, author, status, progress, current_cfi, updated_at
             FROM books WHERE id = ?1",
            params![book_id],
            |r| {
                Ok(BookDeleteSqlScalars {
                    title: r.get(0)?,
                    author: r.get(1)?,
                    status: r.get(2)?,
                    progress: r.get(3)?,
                    current_cfi: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            },
        )
        .optional()?;

    let Some(sql_book) = sql_book else {
        return Ok(None);
    };

    let sync_eval = if has_sync_tables(conn) {
        evaluate_book_survival_on(conn, book_id)?
    } else {
        None
    };

    if let Some(eval) = sync_eval {
        let survival = book_survival_to_view(book_id, &eval);
        let fp = BookDeleteFingerprint {
            sql_book: &sql_book,
            sync_causal_token: Some(&eval.state_token),
            local_children: None,
        };
        let token = sha256_hex_from_json("book_delete_token_v2", &fp)?;
        return Ok(Some((token, survival)));
    }

    let highlights = {
        let mut stmt = conn.prepare(
            "SELECT id, color, note, updated_at FROM highlights WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![book_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let bookmarks = {
        let mut stmt = conn.prepare(
            "SELECT id, label, updated_at FROM bookmarks WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![book_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let vocab_words = {
        let mut stmt = conn.prepare(
            "SELECT id, word, mastery, updated_at FROM vocab_words WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![book_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let chats = {
        let mut stmt = conn.prepare(
            "SELECT id, title, updated_at FROM chats WHERE book_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![book_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let chat_messages = {
        let mut stmt = conn.prepare(
            "SELECT cm.id, cm.chat_id, cm.updated_at
             FROM chat_messages cm
             INNER JOIN chats c ON c.id = cm.chat_id
             WHERE c.book_id = ?1
             ORDER BY cm.id ASC",
        )?;
        let rows = stmt
            .query_map(params![book_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let collections = {
        let mut stmt = conn.prepare(
            "SELECT collection_id FROM collection_books WHERE book_id = ?1 ORDER BY collection_id ASC",
        )?;
        let rows = stmt
            .query_map(params![book_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let fp = BookDeleteFingerprint {
        sql_book: &sql_book,
        sync_causal_token: None,
        local_children: Some(LocalChildrenFingerprint {
            highlights,
            bookmarks,
            vocab_words,
            chats,
            chat_messages,
            collections,
        }),
    };
    let token = sha256_hex_from_json("book_delete_token_v2", &fp)?;
    Ok(Some((token, None)))
}

pub(crate) fn compute_book_delete_token_on(
    conn: &rusqlite::Connection,
    book_id: &str,
) -> AppResult<String> {
    Ok(compute_book_delete_state_on(conn, book_id)?
        .map(|(token, _)| token)
        .unwrap_or_default())
}

fn hash_highlight_delete_token(
    live_color: &str,
    live_note: Option<&str>,
    sync_hl: Option<&HighlightRecord>,
) -> AppResult<String> {
    sha256_hex_from_json("highlight_delete_token", &(live_color, live_note, sync_hl))
}

pub(crate) fn compute_highlight_delete_token_on(
    conn: &rusqlite::Connection,
    highlight_id: &str,
) -> AppResult<String> {
    let live: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT color, note FROM highlights WHERE id = ?1",
            params![highlight_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((live_color, live_note)) = live else {
        return Ok(String::new());
    };
    let sync_hl: Option<HighlightRecord> = if has_sync_tables(conn) {
        conn.query_row(
            "SELECT record_json FROM sync_highlights WHERE id = ?1",
            params![highlight_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string())))
        .transpose()?
    } else {
        None
    };
    hash_highlight_delete_token(&live_color, live_note.as_deref(), sync_hl.as_ref())
}

/// Refuse ordinary unreviewed deletions whenever an entity currently has an
/// unresolved deletion-survival conflict, routing callers back through the
/// explicit Keep / stale-checked Delete review flow.
pub(crate) fn ensure_no_unreviewed_survival_on(
    conn: &rusqlite::Connection,
    entity_kind: &str,
    entity_id: &str,
) -> AppResult<()> {
    if build_entity_survival_view_on(conn, entity_kind, entity_id)?.is_some() {
        return Err(AppError::Other(
            "sync_error:survival_review_required".to_string(),
        ));
    }
    Ok(())
}

/// Refuse any collection delete or membership removal that would suppress a
/// live surviving book (removing its sole remaining surviving child in M2).
/// Returning an error inside `with_synced_tx` rolls back all SQLite writes,
/// sync history, dirty revisions, and local counters atomically while keeping
/// the book file untouched, directing the user to review the book's existing
/// Keep/Delete choice first.
pub(crate) fn ensure_no_book_suppressed_by_collection_change_on(
    tx: &rusqlite::Transaction<'_>,
    book_ids: &[String],
) -> AppResult<()> {
    if !has_sync_tables(tx) {
        return Ok(());
    }
    for bid in book_ids {
        let live_book: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
            params![bid],
            |r| r.get(0),
        )?;
        if !live_book {
            continue;
        }
        let Some(raw_book): Option<String> = tx
            .query_row(
                "SELECT record_json FROM sync_books WHERE id = ?1",
                params![bid],
                |r| r.get(0),
            )
            .optional()?
        else {
            continue;
        };
        let rec: BookRecord =
            serde_json::from_str(&raw_book).map_err(|e| AppError::Other(e.to_string()))?;
        if !sync_record_has_active_deletion(&rec.lifecycle) {
            continue;
        }
        if let Some(eval) = evaluate_book_survival_on(tx, bid)? {
            if !eval.alive {
                return Err(AppError::Other(
                    "sync_error:book_survival_review_required".to_string(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(crate) struct PrunedAncestors {
    pub affected: AffectedIds,
    pub deleted_book_files: Vec<(String, String)>,
}

/// After deleting a child record inside a transaction, re-evaluate affected
/// ancestor entities (`chat`, `collection`, `book`) that carry an active
/// deletion. If the deleted child was the sole reason an ancestor survived,
/// remove the now-suppressed ancestor SQL rows in the same transaction so
/// SQLite stays consistent with M2 replica projection offline and after restart.
pub(crate) fn prune_newly_suppressed_ancestors_on(
    tx: &rusqlite::Transaction<'_>,
    book_id: Option<&str>,
    collection_id: Option<&str>,
    chat_id: Option<&str>,
) -> AppResult<PrunedAncestors> {
    let mut pruned = PrunedAncestors::default();
    if !has_sync_tables(tx) {
        return Ok(pruned);
    }

    if let Some(cid) = chat_id {
        if let Some(raw_chat) = tx
            .query_row(
                "SELECT record_json FROM sync_chats WHERE id = ?1",
                params![cid],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let rec: ChatRecord =
                serde_json::from_str(&raw_chat).map_err(|e| AppError::Other(e.to_string()))?;
            if sync_record_has_active_deletion(&rec.lifecycle) {
                if let Some(eval) = evaluate_entity_survival_on(tx, "chat", cid)? {
                    if !eval.alive {
                        tx.execute(
                            "DELETE FROM chat_messages WHERE chat_id = ?1",
                            params![cid],
                        )?;
                        tx.execute("DELETE FROM chats WHERE id = ?1", params![cid])?;
                        pruned.affected.chat_ids.insert(cid.to_string());
                    }
                }
            }
        }
    }

    if let Some(col_id) = collection_id {
        if let Some(raw_col) = tx
            .query_row(
                "SELECT record_json FROM sync_collections WHERE id = ?1",
                params![col_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let rec: CollectionRecord =
                serde_json::from_str(&raw_col).map_err(|e| AppError::Other(e.to_string()))?;
            if sync_record_has_active_deletion(&rec.lifecycle) {
                if let Some(eval) = evaluate_entity_survival_on(tx, "collection", col_id)? {
                    if !eval.alive {
                        tx.execute(
                            "DELETE FROM collection_books WHERE collection_id = ?1",
                            params![col_id],
                        )?;
                        tx.execute("DELETE FROM collections WHERE id = ?1", params![col_id])?;
                        pruned.affected.collection_ids.insert(col_id.to_string());
                    }
                }
            }
        }
    }

    if let Some(bid) = book_id {
        if let Some(raw_book) = tx
            .query_row(
                "SELECT record_json FROM sync_books WHERE id = ?1",
                params![bid],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let rec: BookRecord =
                serde_json::from_str(&raw_book).map_err(|e| AppError::Other(e.to_string()))?;
            if sync_record_has_active_deletion(&rec.lifecycle) {
                if let Some(eval) = evaluate_book_survival_on(tx, bid)? {
                    if !eval.alive {
                        let file_path: Option<String> = tx
                            .query_row(
                                "SELECT file_path FROM books WHERE id = ?1",
                                params![bid],
                                |r| r.get(0),
                            )
                            .optional()?;
                        tx.execute(
                            "DELETE FROM chat_messages WHERE chat_id IN (SELECT id FROM chats WHERE book_id = ?1)",
                            params![bid],
                        )?;
                        tx.execute("DELETE FROM chats WHERE book_id = ?1", params![bid])?;
                        tx.execute(
                            "DELETE FROM collection_books WHERE book_id = ?1",
                            params![bid],
                        )?;
                        tx.execute("DELETE FROM highlights WHERE book_id = ?1", params![bid])?;
                        tx.execute("DELETE FROM bookmarks WHERE book_id = ?1", params![bid])?;
                        tx.execute("DELETE FROM vocab_words WHERE book_id = ?1", params![bid])?;
                        tx.execute("DELETE FROM book_settings WHERE book_id = ?1", params![bid])?;
                        tx.execute("DELETE FROM books WHERE id = ?1", params![bid])?;
                        pruned.affected.book_ids.insert(bid.to_string());
                        if let Some(rel) = file_path {
                            pruned.deleted_book_files.push((bid.to_string(), rel));
                        }
                    }
                }
            }
        }
    }

    Ok(pruned)
}

pub(crate) fn unlink_pruned_book_files_on_db(db: &Db, deleted_book_files: &[(String, String)]) {
    if deleted_book_files.is_empty() {
        return;
    }
    let rels: Vec<String> = deleted_book_files
        .iter()
        .map(|(_, rel)| rel.clone())
        .collect();
    unlink_deleted_book_files_after_commit(db, &rels);
    for (bid, _) in deleted_book_files {
        let cover_rel = format!("covers/{bid}.img");
        let cover_refs: i64 = db
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM books WHERE cover_path = ?1",
                params![cover_rel],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if cover_refs == 0 {
            let _ = fs::remove_file(db.resolve_path(&cover_rel));
        }
    }
}

pub(crate) fn finalize_pruned_ancestors(core: &Core, pruned: PrunedAncestors) -> AffectedIds {
    for (bid, _) in &pruned.deleted_book_files {
        remove_open_sessions_for_book(core, bid);
    }
    unlink_pruned_book_files_on_db(&core.db, &pruned.deleted_book_files);
    pruned.affected
}

// -----------------------------------------------------------------------------
// Reading Positions View Builder
// -----------------------------------------------------------------------------

fn build_reading_positions_state_on(
    conn: &rusqlite::Connection,
    book_id: &str,
    open_session: Option<&ReadingSession>,
) -> AppResult<Option<ReadingPositionsStateView>> {
    let live_row: Option<(String, i32, Option<String>)> = conn
        .query_row(
            "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
            params![book_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((status_raw, progress, current_cfi)) = live_row else {
        return Ok(None);
    };
    let live_pos = normalize_reading_position(&status_raw, progress, current_cfi)?;

    let local_writer = load_local_state_opt_on(conn)
        .ok()
        .flatten()
        .map(|s| s.writer_id);

    if !has_sync_tables(conn) {
        let state_token = sha256_hex_from_json("reading_pos_local", &live_pos)?;
        return Ok(Some(ReadingPositionsStateView {
            book_id: book_id.to_string(),
            state_token,
            has_conflict: false,
            all_version_tokens: Vec::new(),
            options: vec![ReadingPositionOptionView {
                status: live_pos.status.as_str().to_string(),
                progress: live_pos.progress,
                locator: live_pos.locator,
                version_tokens: Vec::new(),
                is_projected: true,
                is_current_session: open_session.is_some(),
                origin: "this_device".to_string(),
            }],
        }));
    }

    let sync_book: Option<BookRecord> = conn
        .query_row(
            "SELECT record_json FROM sync_books WHERE id = ?1",
            params![book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string())))
        .transpose()?;

    let rs: Option<ReadingStateRecord> = conn
        .query_row(
            "SELECT record_json FROM sync_reading_states WHERE book_id = ?1",
            params![book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string())))
        .transpose()?;

    let Some(rs) = rs else {
        let state_token = sha256_hex_from_json("reading_pos_local", &live_pos)?;
        return Ok(Some(ReadingPositionsStateView {
            book_id: book_id.to_string(),
            state_token,
            has_conflict: false,
            all_version_tokens: Vec::new(),
            options: vec![ReadingPositionOptionView {
                status: live_pos.status.as_str().to_string(),
                progress: live_pos.progress,
                locator: live_pos.locator,
                version_tokens: Vec::new(),
                is_projected: true,
                is_current_session: open_session.is_some(),
                origin: "this_device".to_string(),
            }],
        }));
    };

    let covered = sync_book
        .as_ref()
        .and_then(|b| carried_coverage(&b.lifecycle).remove("reading_state"));
    let effective = rs.position.effective_register(covered.as_ref());
    let state_token = sha256_hex_from_json(
        "reading_positions",
        &(sync_book.as_ref().map(|b| &b.lifecycle), &rs.position),
    )?;

    let all_version_tokens: Vec<String> = effective
        .candidates()
        .iter()
        .map(|c| encode_author_token(c.author))
        .collect();

    let mut groups = effective.grouped_values();
    groups.sort_by_key(|group| {
        std::cmp::Reverse((
            group.value.status == ReadingStatus::Finished,
            group.value.progress,
            group.max_author(),
        ))
    });

    let mut options: Vec<ReadingPositionOptionView> = Vec::with_capacity(groups.len() + 1);
    let mut matched_session = false;
    for (idx, group) in groups.into_iter().enumerate() {
        let is_current_session = open_session.is_some_and(|sess| {
            sess.position == group.value
                && (sess
                    .basis
                    .iter()
                    .any(|bc| group.authors.contains(&bc.author))
                    || group
                        .authors
                        .iter()
                        .any(|a| Some(a.writer) == local_writer)
                    || idx == 0)
        });
        if is_current_session {
            matched_session = true;
        }
        let origin = if is_current_session {
            "this_device".to_string()
        } else {
            classify_origin(&group.authors, local_writer)
        };
        options.push(ReadingPositionOptionView {
            status: group.value.status.as_str().to_string(),
            progress: group.value.progress,
            locator: group.value.locator,
            version_tokens: group
                .authors
                .iter()
                .copied()
                .map(encode_author_token)
                .collect(),
            is_projected: idx == 0,
            is_current_session,
            origin,
        });
    }

    // If an open reader is still on a position that was superseded remotely
    // before the user turned a page locally, expose the open reader's position
    // alongside the saved remote position so the user can choose explicitly
    // without jumping the open reader.
    if let Some(sess) = open_session {
        if !matched_session && !options.iter().any(|o| {
            o.status == sess.position.status.as_str()
                && o.progress == sess.position.progress
                && o.locator == sess.position.locator
        }) {
            options.insert(
                0,
                ReadingPositionOptionView {
                    status: sess.position.status.as_str().to_string(),
                    progress: sess.position.progress,
                    locator: sess.position.locator.clone(),
                    version_tokens: Vec::new(),
                    is_projected: false,
                    is_current_session: true,
                    origin: "this_device".to_string(),
                },
            );
        }
    }

    // Place the open reader's current session first in the picker when present.
    if let Some(pos) = options.iter().position(|o| o.is_current_session) {
        if pos > 0 {
            let item = options.remove(pos);
            options.insert(0, item);
        }
    }

    let has_conflict = options.len() > 1;
    Ok(Some(ReadingPositionsStateView {
        book_id: book_id.to_string(),
        state_token,
        has_conflict,
        all_version_tokens,
        options,
    }))
}

// -----------------------------------------------------------------------------
// Highlight Sync State View Builder
// -----------------------------------------------------------------------------

fn build_highlight_sync_state_on(
    conn: &rusqlite::Connection,
    highlight_id: &str,
) -> AppResult<Option<HighlightSyncStateView>> {
    let live: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT book_id, color, note FROM highlights WHERE id = ?1",
            params![highlight_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((book_id, live_color, live_note)) = live else {
        return Ok(None);
    };

    if !has_sync_tables(conn) {
        let state_token = sha256_hex_from_json("hl_note_local", &live_note)?;
        let delete_state_token =
            hash_highlight_delete_token(&live_color, live_note.as_deref(), None)?;
        return Ok(Some(HighlightSyncStateView {
            highlight_id: highlight_id.to_string(),
            book_id,
            note_state_token: state_token,
            delete_state_token,
            has_note_conflict: false,
            note_variants: vec![NoteVariantView {
                value: live_note,
                version_tokens: Vec::new(),
                origin: "this_device".to_string(),
            }],
            all_note_version_tokens: Vec::new(),
            color: Some(live_color),
            survival: None,
        }));
    }

    let sync_hl: Option<HighlightRecord> = conn
        .query_row(
            "SELECT record_json FROM sync_highlights WHERE id = ?1",
            params![highlight_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string())))
        .transpose()?;

    let Some(hl) = sync_hl else {
        let state_token = sha256_hex_from_json("hl_note_local", &live_note)?;
        let delete_state_token =
            hash_highlight_delete_token(&live_color, live_note.as_deref(), None)?;
        return Ok(Some(HighlightSyncStateView {
            highlight_id: highlight_id.to_string(),
            book_id,
            note_state_token: state_token,
            delete_state_token,
            has_note_conflict: false,
            note_variants: vec![NoteVariantView {
                value: live_note,
                version_tokens: Vec::new(),
                origin: "this_device".to_string(),
            }],
            all_note_version_tokens: Vec::new(),
            color: Some(live_color),
            survival: None,
        }));
    };

    let local_writer = load_local_state_opt_on(conn)
        .ok()
        .flatten()
        .map(|s| s.writer_id);
    let covered = carried_coverage(&hl.lifecycle);
    let effective_note = hl.note.effective_register(covered.get("note"));
    // Hash lifecycle + note ONLY (not color) so an independent concurrent color
    // edit never falsely rejects a user's note resolution save.
    let note_state_token = sha256_hex_from_json("highlight_note", &(&hl.lifecycle, &hl.note))?;
    let delete_state_token =
        hash_highlight_delete_token(&live_color, live_note.as_deref(), Some(&hl))?;
    let all_note_version_tokens: Vec<String> = effective_note
        .candidates()
        .iter()
        .map(|c| encode_author_token(c.author))
        .collect();
    let note_variants: Vec<NoteVariantView> = effective_note
        .grouped_values()
        .into_iter()
        .map(|g| NoteVariantView {
            value: g.value,
            origin: classify_origin(&g.authors, local_writer),
            version_tokens: g.authors.into_iter().map(encode_author_token).collect(),
        })
        .collect();
    let has_note_conflict = note_variants.len() > 1;
    let color = hl
        .color
        .effective_register(covered.get("color"))
        .project_scalar()
        .cloned()
        .or(Some(live_color));
    let survival = build_entity_survival_view_on(conn, "highlight", highlight_id)?;

    Ok(Some(HighlightSyncStateView {
        highlight_id: highlight_id.to_string(),
        book_id: hl.book_id,
        note_state_token,
        delete_state_token,
        has_note_conflict,
        note_variants,
        all_note_version_tokens,
        color,
        survival,
    }))
}

// -----------------------------------------------------------------------------
// Public Core Operations (Wired to Typed Desktop Commands)
// -----------------------------------------------------------------------------

/// Query per-book availability (book & cover independently), position conflict
/// counts, and deletion survival state ONLY for the requested `book_ids`.
pub fn get_book_sync_states(
    core: &Core,
    book_ids: &[String],
) -> AppResult<Vec<BookSyncStateView>> {
    if book_ids.is_empty() {
        return Ok(Vec::new());
    }
    let worker_status = core.sync_worker.status();
    let mut conn = core.db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let sync_ready = has_sync_tables(&tx);
    let active_dest = if sync_ready {
        load_active_destination_on(&tx)
            .ok()
            .flatten()
            .filter(|d| d.status == DestinationStatus::Active)
            .map(|d| d.destination)
    } else {
        None
    };

    let mut out = Vec::with_capacity(book_ids.len());
    let mut seen = BTreeSet::new();
    for book_id in book_ids {
        if !seen.insert(book_id.as_str()) {
            continue;
        }
        let row: Option<(String, Option<String>, bool)> = tx
            .query_row(
                "SELECT file_path, cover_path, (cover_data IS NOT NULL AND LENGTH(cover_data) > 0)
                 FROM books WHERE id = ?1",
                params![book_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((file_path, cover_path, has_cover_data)) = row else {
            continue;
        };

        let sync_book: Option<BookRecord> = if sync_ready {
            tx.query_row(
                "SELECT record_json FROM sync_books WHERE id = ?1",
                params![book_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|raw| serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string())))
            .transpose()?
        } else {
            None
        };

        let avail = classify_book_and_cover_availability(
            &core.db,
            &tx,
            book_id,
            &file_path,
            has_cover_data,
            cover_path.as_deref(),
            sync_book.as_ref(),
            active_dest.as_ref(),
            core.sync_controller.is_controls_enabled(),
            worker_status.state,
            worker_status.last_error_code.as_deref(),
            None,
        );

        let positions = build_reading_positions_state_on(&tx, book_id, None)?;
        let position_variant_count = positions
            .as_ref()
            .map(|p| p.options.len())
            .unwrap_or(1);
        let has_position_conflict = positions.as_ref().is_some_and(|p| p.has_conflict);
        let survival = if sync_ready {
            build_entity_survival_view_on(&tx, "book", book_id)?
        } else {
            None
        };

        out.push(BookSyncStateView {
            book_id: book_id.clone(),
            book_availability: avail.book_availability,
            cover_availability: avail.cover_availability,
            error_code: avail.error_code,
            position_variant_count,
            has_position_conflict,
            survival,
        });
    }
    tx.commit()?;
    Ok(out)
}

/// Query the causal delete token (and active survival review, if any) for a
/// single book right before opening/confirming an ordinary delete modal.
pub fn get_book_delete_state(core: &Core, book_id: &str) -> AppResult<Option<BookDeleteStateView>> {
    let mut conn = core.db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let state = compute_book_delete_state_on(&tx, book_id)?;
    tx.commit()?;
    Ok(state.map(|(delete_state_token, survival)| BookDeleteStateView {
        book_id: book_id.to_string(),
        delete_state_token,
        survival,
    }))
}

/// Open a book for reading after strict streaming SHA-256 verification outside
/// SQLite write locks.
///
/// - Unavailable or corrupt books are never opened, never transition
///   `Unread -> Reading`, and are never treated as deleted.
/// - Opening a `Finished` book stays at 100% with zero sync writes.
/// - Opening an `Unread` book without conflicts transitions `Unread -> Reading`
///   while preserving its saved progress and locator.
/// - Opening a book with competing positions opens at the projected position
///   without resolving or mutating the conflict, retaining a non-superseding
///   session basis.
pub fn open_reading_session(core: &Core, book_id: &str) -> AppResult<OpenReadingSessionResult> {
    let worker_status = core.sync_worker.status();

    // Phase 1: Read metadata via reader connection (no write lock).
    let (file_path, cover_path, has_cover_data, sync_book, active_dest) = {
        let mut conn = core.db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let row: Option<(String, Option<String>, bool)> = tx
            .query_row(
                "SELECT file_path, cover_path, (cover_data IS NOT NULL AND LENGTH(cover_data) > 0)
                 FROM books WHERE id = ?1",
                params![book_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((file_path, cover_path, has_cover_data)) = row else {
            return Err(AppError::Other(format!("Book not found: {book_id}")));
        };
        let sync_ready = has_sync_tables(&tx);
        let sync_book: Option<BookRecord> = if sync_ready {
            tx.query_row(
                "SELECT record_json FROM sync_books WHERE id = ?1",
                params![book_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|raw| serde_json::from_str(&raw).map_err(|e| AppError::Other(e.to_string())))
            .transpose()?
        } else {
            None
        };
        let active_dest = if sync_ready {
            load_active_destination_on(&tx)
                .ok()
                .flatten()
                .filter(|d| d.status == DestinationStatus::Active)
                .map(|d| d.destination)
        } else {
            None
        };
        tx.commit()?;
        (file_path, cover_path, has_cover_data, sync_book, active_dest)
    };

    // Phase 2: Strict streaming SHA-256 verification OUTSIDE any SQLite lock.
    let abs_file = core.db.resolve_path(&file_path);
    let strict_verify: Result<(), &'static str> = match &sync_book {
        Some(rec) => {
            if !abs_file.exists() {
                Err("missing")
            } else if fs::symlink_metadata(&abs_file)
                .ok()
                .is_some_and(|m| m.file_type().is_symlink() || !m.file_type().is_file())
            {
                Err("verification_failed")
            } else {
                match Sha256Digest::parse_canonical(&rec.file_ref.digest) {
                    Ok(digest) => {
                        let lib_id = active_dest
                            .as_ref()
                            .map(|d| d.library_id.clone())
                            .unwrap_or_else(|| {
                                LibraryId::parse("local-verify").expect("valid literal library id")
                            });
                        let obj_key = ObjectKey::blob(lib_id, digest.clone());
                        verify_blob_file_streaming(
                            &obj_key,
                            &abs_file,
                            &digest,
                            rec.file_ref.byte_length,
                        )
                        .map(|_| ())
                        .map_err(|_| "verification_failed")
                    }
                    Err(_) => Err("verification_failed"),
                }
            }
        }
        None => {
            let (ok, corrupt) = check_regular_file_fast(&abs_file, None);
            if ok {
                Ok(())
            } else if corrupt {
                Err("verification_failed")
            } else {
                Err("missing")
            }
        }
    };

    // If strict verification detected corrupt bytes on disk for an active synced
    // book without an existing queue row, recheck active binding, book liveness,
    // and current file_ref inside the write transaction after hashing so
    // disconnect, account switch, deletion, or replacement cannot reinsert
    // obsolete queue work.
    if strict_verify == Err("verification_failed") {
        if let (Some(ref dest), Some(ref rec)) = (&active_dest, &sync_book) {
            if let Ok(digest) = Sha256Digest::parse_canonical(&rec.file_ref.digest) {
                let obj_key = ObjectKey::blob(dest.library_id.clone(), digest.clone());
                let now = chrono::Utc::now().timestamp_millis();
                let enqueued = core
                    .db
                    .with_tx(|tx| {
                        if !has_download_queue_table(tx) || !has_sync_tables(tx) {
                            return Ok(false);
                        }
                        let current_active = load_active_destination_on(tx)
                            .ok()
                            .flatten()
                            .filter(|d| d.status == DestinationStatus::Active)
                            .map(|d| d.destination);
                        if current_active.as_ref() != Some(dest) {
                            return Ok(false);
                        }
                        let book_still_exists: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
                            params![book_id],
                            |r| r.get(0),
                        )?;
                        if !book_still_exists {
                            return Ok(false);
                        }
                        let fresh_sync_book: Option<BookRecord> = tx
                            .query_row(
                                "SELECT record_json FROM sync_books WHERE id = ?1",
                                params![book_id],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()?
                            .map(|raw| {
                                serde_json::from_str(&raw)
                                    .map_err(|e| AppError::Other(e.to_string()))
                            })
                            .transpose()?;
                        let Some(fresh_rec) = fresh_sync_book else {
                            return Ok(false);
                        };
                        if fresh_rec.file_ref.digest != rec.file_ref.digest
                            || fresh_rec.file_ref.byte_length != rec.file_ref.byte_length
                        {
                            return Ok(false);
                        }
                        if sync_record_has_active_deletion(&fresh_rec.lifecycle) {
                            let alive = evaluate_book_survival_on(tx, book_id)?
                                .is_some_and(|e| e.alive);
                            if !alive {
                                return Ok(false);
                            }
                        }
                        let existing: Option<String> = tx
                            .query_row(
                                "SELECT status FROM sync_download_queue
                                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                                   AND book_id = ?4 AND asset_kind = 'book_file'",
                                params![
                                    dest.provider,
                                    dest.account_id,
                                    dest.library_id.as_str(),
                                    book_id,
                                ],
                                |r| r.get(0),
                            )
                            .optional()?;
                        if existing.is_none() {
                            tx.execute(
                                "INSERT INTO sync_download_queue
                                   (provider, account_id, library_id, book_id, asset_kind, digest,
                                    byte_length, media_type, object_key, status, attempt_count,
                                    next_retry_at, staged_rel_path, last_error, created_at, updated_at)
                                 VALUES (?1, ?2, ?3, ?4, 'book_file', ?5, ?6, ?7, ?8, 'failed', 1,
                                         NULL, NULL, 'blob verification failed: local copy mismatch', ?9, ?9)",
                                params![
                                    dest.provider,
                                    dest.account_id,
                                    dest.library_id.as_str(),
                                    book_id,
                                    digest.as_prefixed_str(),
                                    rec.file_ref.byte_length as i64,
                                    rec.file_ref.media_type,
                                    obj_key.as_str(),
                                    now,
                                ],
                            )?;
                            return Ok(true);
                        }
                        Ok(false)
                    })
                    .unwrap_or(false);
                if enqueued {
                    emit_single_book_affected(core, book_id);
                }
            }
        }
    }

    let avail = {
        let conn = core.db.reader();
        classify_book_and_cover_availability(
            &core.db,
            &conn,
            book_id,
            &file_path,
            has_cover_data,
            cover_path.as_deref(),
            sync_book.as_ref(),
            active_dest.as_ref(),
            core.sync_controller.is_controls_enabled(),
            worker_status.state,
            worker_status.last_error_code.as_deref(),
            Some(strict_verify),
        )
    };

    if avail.book_availability != "ready" {
        let conn = core.db.reader();
        let survival = build_entity_survival_view_on(&conn, "book", book_id)?;
        return Ok(OpenReadingSessionResult {
            opened: false,
            session_id: None,
            book_availability: avail.book_availability,
            cover_availability: avail.cover_availability,
            error_code: avail.error_code,
            position: None,
            positions: None,
            survival,
        });
    }

    // Phase 3: Atomically capture session basis and perform Unread -> Reading
    // ONLY when there is no unresolved reading-position conflict.
    let (session, mutated_status) = with_synced_tx(&core.db, |tx, ctx| {
        let live_row: Option<(String, i32, Option<String>)> = tx
            .query_row(
                "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
                params![book_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((status_raw, cur_progress, cur_cfi)) = live_row else {
            return Err(AppError::Other(format!("Book not found: {book_id}")));
        };
        let current = normalize_reading_position(&status_raw, cur_progress, cur_cfi)?;

        let sync_book_row = SyncTxContext::load_book(tx, book_id)?;
        let sync_rs_row = SyncTxContext::load_reading_state(tx, book_id)?;

        let (has_conflict, projected_pos, non_conflict_basis, local_writer_basis) =
            if let Some(ref rs) = sync_rs_row {
                let covered = sync_book_row
                    .as_ref()
                    .and_then(|b| carried_coverage(&b.lifecycle).remove("reading_state"));
                let proj = rs.project_with_coverage(covered.as_ref());
                let writer = ctx.writer_id();
                let own_candidates: Vec<FieldCandidate<ReadingPosition>> = rs
                    .position
                    .candidates()
                    .iter()
                    .filter(|c| c.author.writer == writer)
                    .cloned()
                    .collect();
                (
                    proj.has_conflict,
                    proj.projected.unwrap_or_else(|| current.clone()),
                    rs.position.candidates().to_vec(),
                    own_candidates,
                )
            } else {
                (false, current.clone(), Vec::new(), Vec::new())
            };

        if has_conflict {
            // Do not mutate or resolve competing positions on open. Use ONLY
            // our own writer's surviving candidate(s) (or empty basis if none)
            // so future genuine turns never supersede unseen remote positions.
            let session = ReadingSession::new(projected_pos, local_writer_basis)
                .map_err(|e| AppError::Other(e.to_string()))?;
            return Ok((session, false));
        }

        if let Some(next) = projected_pos.open() {
            let now = ctx.now();
            tx.execute(
                "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
                params![
                    next.status.as_str(),
                    i32::from(next.progress),
                    next.locator,
                    now,
                    book_id,
                ],
            )?;
            let cand = ctx.record_reading_position_returning_candidate(tx, book_id, next.clone())?;
            let basis = cand.into_iter().collect();
            let session =
                ReadingSession::new(next, basis).map_err(|e| AppError::Other(e.to_string()))?;
            Ok((session, true))
        } else {
            let session = ReadingSession::new(projected_pos, non_conflict_basis)
                .map_err(|e| AppError::Other(e.to_string()))?;
            Ok((session, false))
        }
    })?;

    let session_id = Uuid::new_v4().to_string();
    {
        let mut guard = core
            .reading_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(
            session_id.clone(),
            OpenReadingSession {
                session_id: session_id.clone(),
                book_id: book_id.to_string(),
                session: session.clone(),
            },
        );
    }

    if mutated_status {
        emit_single_book_affected(core, book_id);
    }

    let (positions, survival) = {
        let conn = core.db.reader();
        let positions = build_reading_positions_state_on(&conn, book_id, Some(&session))?;
        let survival = build_entity_survival_view_on(&conn, "book", book_id)?;
        (positions, survival)
    };

    Ok(OpenReadingSessionResult {
        opened: true,
        session_id: Some(session_id),
        book_availability: "ready".to_string(),
        cover_availability: avail.cover_availability,
        error_code: None,
        position: Some(ReadingPositionView::from(&session.position)),
        positions,
        survival,
    })
}

/// Close an open reading session (queued via `run_ordered` so all prior page
/// turns commit first and any late callbacks arriving after close are ignored).
pub fn close_reading_session(core: &Core, session_id: &str) -> AppResult<()> {
    let mut guard = core
        .reading_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.remove(session_id);
    Ok(())
}

/// Refresh any open reading session(s) for `book_id` after an explicit external
/// status change (`mark_finished`, `update_book_status`) on this device.
pub(crate) fn update_open_sessions_for_book(
    core: &Core,
    book_id: &str,
    new_position: &ReadingPosition,
    new_candidate: Option<&FieldCandidate<ReadingPosition>>,
) {
    let mut guard = core
        .reading_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for entry in guard.values_mut() {
        if entry.book_id == book_id {
            entry.session.position = new_position.clone();
            if let Some(cand) = new_candidate {
                entry.session.basis = vec![cand.clone()];
            }
        }
    }
}

/// Remove any open reading sessions for a deleted book.
pub(crate) fn remove_open_sessions_for_book(core: &Core, book_id: &str) {
    let mut guard = core
        .reading_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, entry| entry.book_id != book_id);
}

/// Process a relocation callback for an open reading session.
///
/// - Unknown or closed `session_id` (stale/late callback) is ignored cleanly.
/// - `initial_layout` callbacks never mutate an open session (Unread -> Reading
///   already ran in `open_reading_session`, and Finished stays at 100%).
/// - Unchanged relocations and Finished-at-same-locator restores are no-ops.
/// - Genuine page turns advance ONLY this session's causal basis without
///   superseding unseen remote positions, keeping `books` aligned with the
///   deterministic M2 projection.
pub(crate) fn update_reading_progress_in_session(
    core: &Core,
    book_id: &str,
    session_id: &str,
    progress: i32,
    cfi: Option<&str>,
    initial_layout: bool,
) -> AppResult<()> {
    let Some(current_session) = ({
        let guard = core
            .reading_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .filter(|e| e.book_id == book_id)
            .map(|e| e.session.clone())
    }) else {
        // Stale or closed session callback: ignore safely.
        return Ok(());
    };

    if initial_layout {
        return Ok(());
    }

    let clamped = progress.clamp(0, 100) as u8;
    let locator = cfi.map(str::to_string);
    let Some(next) = current_session
        .position
        .relocate(clamped, locator)
        .map_err(|e| AppError::Other(e.to_string()))?
    else {
        return Ok(());
    };

    let outcome = with_synced_tx(&core.db, |tx, ctx| {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
            params![book_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let now = ctx.now();
        let sync_res = ctx.record_reading_position_from_session(
            tx,
            book_id,
            next.clone(),
            &current_session.basis,
        )?;
        match sync_res {
            Some((cand, proj)) => {
                let visible = proj.projected.unwrap_or_else(|| next.clone());
                tx.execute(
                    "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
                    params![
                        visible.status.as_str(),
                        i32::from(visible.progress),
                        visible.locator,
                        now,
                        book_id,
                    ],
                )?;
                let updated = ReadingSession::new(cand.value.clone(), vec![cand])
                    .map_err(|e| AppError::Other(e.to_string()))?;
                Ok(Some(updated))
            }
            None => {
                tx.execute(
                    "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
                    params![
                        next.status.as_str(),
                        i32::from(next.progress),
                        next.locator,
                        now,
                        book_id,
                    ],
                )?;
                let mut updated = current_session.clone();
                updated.position = next.clone();
                Ok(Some(updated))
            }
        }
    })?;

    match outcome {
        Some(updated_session) => {
            {
                let mut guard = core
                    .reading_sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get_mut(session_id) {
                    if entry.book_id == book_id {
                        entry.session = updated_session;
                    }
                }
            }
            emit_single_book_affected(core, book_id);
        }
        None => {
            remove_open_sessions_for_book(core, book_id);
        }
    }
    Ok(())
}

/// Return all distinct saved reading positions for `book_id` (plus the open
/// session's current position if it has not yet written a competing version).
pub fn get_reading_positions(
    core: &Core,
    book_id: &str,
    session_id: Option<&str>,
) -> AppResult<ReadingPositionsStateView> {
    let open_session = session_id.and_then(|sid| {
        let guard = core
            .reading_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(sid)
            .filter(|e| e.book_id == book_id)
            .map(|e| e.session.clone())
    });

    let conn = core.db.reader();
    build_reading_positions_state_on(&conn, book_id, open_session.as_ref())?
        .ok_or_else(|| AppError::Other(format!("Book not found: {book_id}")))
}

/// Atomically resolve competing reading positions after checking in the SAME
/// `BEGIN IMMEDIATE` transaction that `expected_state_token` and
/// `shown_version_tokens` still match current core state exactly.
#[allow(clippy::too_many_arguments)]
pub fn resolve_reading_position_choice(
    core: &Core,
    book_id: &str,
    session_id: Option<&str>,
    status_raw: &str,
    progress: u8,
    locator: Option<String>,
    shown_version_tokens: &[String],
    expected_state_token: &str,
) -> AppResult<ResolveReadingPositionResult> {
    let parsed_status = parse_reading_status(status_raw)?;
    let chosen = ReadingPosition::new(parsed_status, progress, locator)
        .map_err(|e| AppError::Other(format!("invalid reading position: {e}")))?;
    let shown_authors = decode_author_tokens(shown_version_tokens)?;

    let open_session_before = session_id.and_then(|sid| {
        let guard = core
            .reading_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(sid)
            .filter(|e| e.book_id == book_id)
            .map(|e| e.session.clone())
    });

    enum TxOutcome {
        NotFound,
        Stale(ReadingPositionsStateView),
        Resolved {
            new_session: ReadingSession,
            changed_db: bool,
        },
    }

    let outcome = with_synced_tx(&core.db, |tx, ctx| {
        let live_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
            params![book_id],
            |r| r.get(0),
        )?;
        if !live_exists {
            return Ok(TxOutcome::NotFound);
        }

        let Some(current_view) =
            build_reading_positions_state_on(tx, book_id, open_session_before.as_ref())?
        else {
            return Ok(TxOutcome::NotFound);
        };

        // Strict atomic freshness check: rejects any change since display,
        // including a newer counter from an already-known writer.
        let current_set: BTreeSet<&str> = current_view
            .all_version_tokens
            .iter()
            .map(String::as_str)
            .collect();
        let shown_set: BTreeSet<&str> = shown_version_tokens.iter().map(String::as_str).collect();
        if current_view.state_token != expected_state_token || current_set != shown_set {
            return Ok(TxOutcome::Stale(current_view));
        }

        // Check book liveness in sync_books when captured.
        if let Some(book_eval) = evaluate_book_survival_on(tx, book_id)? {
            if !book_eval.alive {
                return Ok(TxOutcome::NotFound);
            }
        }

        let sync_book = SyncTxContext::load_book(tx, book_id)?;
        let sync_rs = SyncTxContext::load_reading_state(tx, book_id)?;
        let Some(mut rs) = sync_rs else {
            // Pure local-only book (sync not recording).
            let now = ctx.now();
            tx.execute(
                "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
                params![
                    chosen.status.as_str(),
                    i32::from(chosen.progress),
                    chosen.locator,
                    now,
                    book_id,
                ],
            )?;
            let sess = ReadingSession::new(chosen.clone(), Vec::new())
                .map_err(|e| AppError::Other(e.to_string()))?;
            return Ok(TxOutcome::Resolved {
                new_session: sess,
                changed_db: true,
            });
        };

        let covered = sync_book
            .as_ref()
            .and_then(|b| carried_coverage(&b.lifecycle).remove("reading_state"));
        let effective = rs.position.effective_register(covered.as_ref());
        let eff_candidates = effective.candidates();

        // If core ALREADY has this exact sole candidate (e.g. reader chose
        // the remote position that arrived while the reader stayed on its old
        // page), advance the open session without minting a redundant edit!
        if eff_candidates.len() == 1 && eff_candidates[0].value == chosen {
            let sess = ReadingSession::new(chosen.clone(), eff_candidates.to_vec())
                .map_err(|e| AppError::Other(e.to_string()))?;
            return Ok(TxOutcome::Resolved {
                new_session: sess,
                changed_db: false,
            });
        }

        if !ctx.is_recording() {
            let now = ctx.now();
            tx.execute(
                "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
                params![
                    chosen.status.as_str(),
                    i32::from(chosen.progress),
                    chosen.locator,
                    now,
                    book_id,
                ],
            )?;
            let sess = ReadingSession::new(chosen.clone(), Vec::new())
                .map_err(|e| AppError::Other(e.to_string()))?;
            return Ok(TxOutcome::Resolved {
                new_session: sess,
                changed_db: true,
            });
        }

        let mut basis: Vec<AuthoringPair> = shown_authors.clone();
        for c in rs.position.candidates() {
            if !eff_candidates.iter().any(|ec| ec.author == c.author)
                && !basis.contains(&c.author)
            {
                basis.push(c.author);
            }
        }

        let author = ctx.peek_next_author()?;
        let cand = rs
            .position
            .author_based_on(book_id, author, chosen.clone(), &basis)
            .map_err(|e| AppError::Other(format!("resolve_reading_position_choice: {e}")))?;
        ctx.commit_peeked_author(author);
        ctx.save_reading_state(tx, &rs)?;
        ctx.record_dirty_field(
            tx,
            SyncDomain::ReadingStates,
            book_id,
            "",
            "position",
            cand.author,
            &cand.supersedes,
        )?;

        let proj = rs.project_with_coverage(covered.as_ref());
        let visible = proj.projected.unwrap_or_else(|| chosen.clone());
        let now = ctx.now();
        tx.execute(
            "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
            params![
                visible.status.as_str(),
                i32::from(visible.progress),
                visible.locator,
                now,
                book_id,
            ],
        )?;
        let sess = ReadingSession::new(cand.value.clone(), vec![cand])
            .map_err(|e| AppError::Other(e.to_string()))?;
        Ok(TxOutcome::Resolved {
            new_session: sess,
            changed_db: true,
        })
    })?;

    match outcome {
        TxOutcome::NotFound => Ok(ResolveReadingPositionResult {
            status: "not_found".to_string(),
            position: None,
            positions: None,
        }),
        TxOutcome::Stale(fresh) => Ok(ResolveReadingPositionResult {
            status: "stale".to_string(),
            position: None,
            positions: Some(fresh),
        }),
        TxOutcome::Resolved {
            new_session,
            changed_db,
        } => {
            if let Some(sid) = session_id {
                let mut guard = core
                    .reading_sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get_mut(sid) {
                    if entry.book_id == book_id {
                        entry.session = new_session.clone();
                    }
                }
            }
            if changed_db {
                emit_single_book_affected(core, book_id);
            }
            let conn = core.db.reader();
            let updated_positions =
                build_reading_positions_state_on(&conn, book_id, Some(&new_session))?;
            Ok(ResolveReadingPositionResult {
                status: "resolved".to_string(),
                position: Some(ReadingPositionView::from(&new_session.position)),
                positions: updated_positions,
            })
        }
    }
}

/// Query note-conflict variants and deletion-survival info ONLY for the
/// requested `highlight_ids`.
pub fn get_highlight_sync_states(
    core: &Core,
    highlight_ids: &[String],
) -> AppResult<Vec<HighlightSyncStateView>> {
    if highlight_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = core.db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let mut out = Vec::with_capacity(highlight_ids.len());
    let mut seen = BTreeSet::new();
    for id in highlight_ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        if let Some(view) = build_highlight_sync_state_on(&tx, id)? {
            out.push(view);
        }
    }
    tx.commit()?;
    Ok(out)
}

/// Atomically save a resolved highlight note (single text, combined draft, or
/// cleared note) after verifying `expected_state_token` and
/// `shown_version_tokens` inside the same `BEGIN IMMEDIATE` transaction.
pub fn resolve_highlight_note_choice(
    core: &Core,
    highlight_id: &str,
    note: Option<String>,
    shown_version_tokens: &[String],
    expected_state_token: &str,
) -> AppResult<ResolveHighlightNoteResult> {
    let chosen_note = note.filter(|s| !s.is_empty());
    let shown_authors = decode_author_tokens(shown_version_tokens)?;

    enum TxOutcome {
        NotFound,
        Stale(Box<HighlightSyncStateView>),
        Resolved {
            book_id: String,
            projected_note: Option<String>,
        },
    }

    let outcome = with_synced_tx(&core.db, |tx, ctx| {
        let Some(current_view) = build_highlight_sync_state_on(tx, highlight_id)? else {
            return Ok(TxOutcome::NotFound);
        };

        let current_set: BTreeSet<&str> = current_view
            .all_note_version_tokens
            .iter()
            .map(String::as_str)
            .collect();
        let shown_set: BTreeSet<&str> = shown_version_tokens.iter().map(String::as_str).collect();
        if current_view.note_state_token != expected_state_token || current_set != shown_set {
            return Ok(TxOutcome::Stale(Box::new(current_view)));
        }

        let Some(mut hl) = SyncTxContext::load_highlight(tx, highlight_id)? else {
            let now = ctx.now();
            tx.execute(
                "UPDATE highlights SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![chosen_note, now, highlight_id],
            )?;
            return Ok(TxOutcome::Resolved {
                book_id: current_view.book_id,
                projected_note: chosen_note.clone(),
            });
        };

        if !hl.evaluate_intrinsic().is_intrinsically_alive() {
            return Ok(TxOutcome::NotFound);
        }

        let book_id = hl.book_id.clone();
        if let Some(book_eval) = evaluate_book_survival_on(tx, &book_id)? {
            if !book_eval.alive {
                return Ok(TxOutcome::NotFound);
            }
        }

        let covered = carried_coverage(&hl.lifecycle);
        let effective = hl.note.effective_register(covered.get("note"));
        let eff_candidates = effective.candidates();

        if !ctx.is_recording() {
            let now = ctx.now();
            tx.execute(
                "UPDATE highlights SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![chosen_note, now, highlight_id],
            )?;
            return Ok(TxOutcome::Resolved {
                book_id,
                projected_note: chosen_note.clone(),
            });
        }

        if eff_candidates.len() == 1 && eff_candidates[0].value == chosen_note {
            return Ok(TxOutcome::Resolved {
                book_id,
                projected_note: chosen_note.clone(),
            });
        }

        let mut basis: Vec<AuthoringPair> = shown_authors.clone();
        for c in hl.note.candidates() {
            if !eff_candidates.iter().any(|ec| ec.author == c.author)
                && !basis.contains(&c.author)
            {
                basis.push(c.author);
            }
        }

        let author = ctx.peek_next_author()?;
        let cand = hl
            .note
            .author_based_on(highlight_id, author, chosen_note.clone(), &basis)
            .map_err(|e| AppError::Other(format!("resolve_highlight_note_choice: {e}")))?;
        ctx.commit_peeked_author(author);
        ctx.save_highlight(tx, &hl)?;
        ctx.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            highlight_id,
            "",
            "note",
            cand.author,
            &cand.supersedes,
        )?;

        let projected = hl.project();
        let now = ctx.now();
        tx.execute(
            "UPDATE highlights SET note = ?1, updated_at = ?2 WHERE id = ?3",
            params![projected.note, now, highlight_id],
        )?;
        Ok(TxOutcome::Resolved {
            book_id,
            projected_note: projected.note,
        })
    })?;

    match outcome {
        TxOutcome::NotFound => Ok(ResolveHighlightNoteResult {
            status: "not_found".to_string(),
            note: None,
            highlight_state: None,
        }),
        TxOutcome::Stale(fresh) => Ok(ResolveHighlightNoteResult {
            status: "stale".to_string(),
            note: None,
            highlight_state: Some(*fresh),
        }),
        TxOutcome::Resolved {
            book_id,
            projected_note,
        } => {
            let mut affected = AffectedIds::default();
            affected.highlight_ids.insert(highlight_id.to_string());
            affected.book_ids.insert(book_id);
            emit_affected_ids(core, &affected);
            let conn = core.db.reader();
            let updated = build_highlight_sync_state_on(&conn, highlight_id)?;
            Ok(ResolveHighlightNoteResult {
                status: "resolved".to_string(),
                note: projected_note,
                highlight_state: updated,
            })
        }
    }
}

/// Query active deletion-survival entries ONLY for the requested entity IDs.
pub fn get_entity_survivals(
    core: &Core,
    entity_kind: &str,
    entity_ids: &[String],
) -> AppResult<Vec<EntitySurvivalView>> {
    if entity_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = core.db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    if !has_sync_tables(&tx) {
        tx.commit()?;
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for id in entity_ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        if let Some(view) = build_entity_survival_view_on(&tx, entity_kind, id)? {
            out.push(view);
        }
    }
    tx.commit()?;
    Ok(out)
}

fn affected_for_entity(
    entity_kind: &str,
    entity_id: &str,
    book_id: Option<&str>,
) -> AffectedIds {
    let mut affected = AffectedIds::default();
    match entity_kind {
        "book" => {
            affected.book_ids.insert(entity_id.to_string());
        }
        "highlight" => {
            affected.highlight_ids.insert(entity_id.to_string());
        }
        "bookmark" => {
            affected.bookmark_ids.insert(entity_id.to_string());
        }
        "vocab_word" => {
            affected.vocab_ids.insert(entity_id.to_string());
        }
        "collection" => {
            affected.collection_ids.insert(entity_id.to_string());
        }
        "chat" => {
            affected.chat_ids.insert(entity_id.to_string());
        }
        _ => {}
    }
    if let Some(bid) = book_id {
        affected.book_ids.insert(bid.to_string());
    }
    affected
}

/// Atomically Keep a record that survived deletion, superseding ONLY the
/// `shown_deletion_tokens` verified against `expected_state_token` inside the
/// same `BEGIN IMMEDIATE` transaction.
pub fn keep_survived_entity(
    core: &Core,
    entity_kind: &str,
    entity_id: &str,
    shown_deletion_tokens: &[String],
    expected_state_token: &str,
) -> AppResult<EntitySurvivalActionResult> {
    let shown_deletions = decode_author_tokens(shown_deletion_tokens)?;

    enum TxOutcome {
        NotFound,
        Stale(Option<EntitySurvivalView>),
        Kept { book_id: Option<String> },
    }

    let outcome = with_synced_tx(&core.db, |tx, ctx| {
        let Some(current) = build_entity_survival_view_on(tx, entity_kind, entity_id)? else {
            return Ok(TxOutcome::NotFound);
        };
        let current_set: BTreeSet<&str> = current
            .deletion_version_tokens
            .iter()
            .map(String::as_str)
            .collect();
        let shown_set: BTreeSet<&str> = shown_deletion_tokens.iter().map(String::as_str).collect();
        if current.state_token != expected_state_token || current_set != shown_set {
            return Ok(TxOutcome::Stale(Some(current)));
        }

        if !ctx.is_recording() {
            return Ok(TxOutcome::Kept {
                book_id: current.book_id,
            });
        }

        match entity_kind {
            "book" => {
                let mut rec = SyncTxContext::load_book(tx, entity_id)?
                    .ok_or_else(|| AppError::Other(format!("book missing: {entity_id}")))?;
                let author = ctx.peek_next_author()?;
                let cand =
                    author_keep(&mut rec.lifecycle, "book", entity_id, author, &shown_deletions)
                        .map_err(|e| AppError::Other(format!("keep_book: {e}")))?;
                ctx.commit_peeked_author(author);
                ctx.save_book(tx, &rec, false)?;
                ctx.record_dirty_field(
                    tx,
                    SyncDomain::Books,
                    entity_id,
                    "",
                    "lifecycle",
                    cand.author,
                    &cand.supersedes,
                )?;
            }
            "highlight" => {
                let mut rec = SyncTxContext::load_highlight(tx, entity_id)?
                    .ok_or_else(|| AppError::Other(format!("highlight missing: {entity_id}")))?;
                let author = ctx.peek_next_author()?;
                let cand = author_keep(
                    &mut rec.lifecycle,
                    "highlight",
                    entity_id,
                    author,
                    &shown_deletions,
                )
                .map_err(|e| AppError::Other(format!("keep_highlight: {e}")))?;
                ctx.commit_peeked_author(author);
                ctx.save_highlight(tx, &rec)?;
                ctx.record_dirty_field(
                    tx,
                    SyncDomain::Highlights,
                    entity_id,
                    "",
                    "lifecycle",
                    cand.author,
                    &cand.supersedes,
                )?;
            }
            "bookmark" => {
                let mut rec = SyncTxContext::load_bookmark(tx, entity_id)?
                    .ok_or_else(|| AppError::Other(format!("bookmark missing: {entity_id}")))?;
                let author = ctx.peek_next_author()?;
                let cand = author_keep(
                    &mut rec.lifecycle,
                    "bookmark",
                    entity_id,
                    author,
                    &shown_deletions,
                )
                .map_err(|e| AppError::Other(format!("keep_bookmark: {e}")))?;
                ctx.commit_peeked_author(author);
                ctx.save_bookmark(tx, &rec)?;
                ctx.record_dirty_field(
                    tx,
                    SyncDomain::Bookmarks,
                    entity_id,
                    "",
                    "lifecycle",
                    cand.author,
                    &cand.supersedes,
                )?;
            }
            "vocab_word" => {
                let mut rec = SyncTxContext::load_vocab(tx, entity_id)?
                    .ok_or_else(|| AppError::Other(format!("vocab missing: {entity_id}")))?;
                let author = ctx.peek_next_author()?;
                let cand = author_keep(
                    &mut rec.lifecycle,
                    "vocab_word",
                    entity_id,
                    author,
                    &shown_deletions,
                )
                .map_err(|e| AppError::Other(format!("keep_vocab_word: {e}")))?;
                ctx.commit_peeked_author(author);
                ctx.save_vocab(tx, &rec)?;
                ctx.record_dirty_field(
                    tx,
                    SyncDomain::VocabWords,
                    entity_id,
                    "",
                    "lifecycle",
                    cand.author,
                    &cand.supersedes,
                )?;
            }
            "collection" => {
                let mut rec = SyncTxContext::load_collection(tx, entity_id)?
                    .ok_or_else(|| AppError::Other(format!("collection missing: {entity_id}")))?;
                let author = ctx.peek_next_author()?;
                let cand = author_keep(
                    &mut rec.lifecycle,
                    "collection",
                    entity_id,
                    author,
                    &shown_deletions,
                )
                .map_err(|e| AppError::Other(format!("keep_collection: {e}")))?;
                ctx.commit_peeked_author(author);
                ctx.save_collection(tx, &rec)?;
                ctx.record_dirty_field(
                    tx,
                    SyncDomain::Collections,
                    entity_id,
                    "",
                    "lifecycle",
                    cand.author,
                    &cand.supersedes,
                )?;
            }
            "chat" => {
                let mut rec = SyncTxContext::load_chat(tx, entity_id)?
                    .ok_or_else(|| AppError::Other(format!("chat missing: {entity_id}")))?;
                let author = ctx.peek_next_author()?;
                let cand =
                    author_keep(&mut rec.lifecycle, "chat", entity_id, author, &shown_deletions)
                        .map_err(|e| AppError::Other(format!("keep_chat: {e}")))?;
                ctx.commit_peeked_author(author);
                ctx.save_chat(tx, &rec)?;
                ctx.record_dirty_field(
                    tx,
                    SyncDomain::Chats,
                    entity_id,
                    "",
                    "lifecycle",
                    cand.author,
                    &cand.supersedes,
                )?;
            }
            other => {
                return Err(AppError::Other(format!(
                    "unsupported entity_kind for keep: {other}"
                )));
            }
        }

        Ok(TxOutcome::Kept {
            book_id: current.book_id,
        })
    })?;

    match outcome {
        TxOutcome::NotFound => Ok(EntitySurvivalActionResult {
            status: "not_found".to_string(),
            survival: None,
        }),
        TxOutcome::Stale(fresh) => Ok(EntitySurvivalActionResult {
            status: "stale".to_string(),
            survival: fresh,
        }),
        TxOutcome::Kept { book_id } => {
            let affected = affected_for_entity(entity_kind, entity_id, book_id.as_deref());
            emit_affected_ids(core, &affected);
            let conn = core.db.reader();
            let remaining = build_entity_survival_view_on(&conn, entity_kind, entity_id)?;
            Ok(EntitySurvivalActionResult {
                status: "kept".to_string(),
                survival: remaining,
            })
        }
    }
}

/// Atomically re-delete a record (and its observed descendants) that survived
/// a concurrent deletion ONLY if `expected_state_token` still matches the
/// entity AND every descendant inside the same `BEGIN IMMEDIATE` transaction.
pub fn delete_survived_entity(
    core: &Core,
    entity_kind: &str,
    entity_id: &str,
    expected_state_token: &str,
) -> AppResult<EntitySurvivalActionResult> {
    enum TxOutcome {
        NotFound,
        Stale(Option<EntitySurvivalView>),
        Deleted {
            affected: AffectedIds,
            deleted_book_files: Vec<(String, String)>,
        },
    }

    let outcome = with_synced_tx(&core.db, |tx, ctx| {
        if entity_kind == "book" {
            let Some(eval) = evaluate_book_survival_on(tx, entity_id)? else {
                return Ok(TxOutcome::NotFound);
            };
            if !eval.alive {
                return Ok(TxOutcome::NotFound);
            }
            if eval.state_token != expected_state_token {
                return Ok(TxOutcome::Stale(book_survival_to_view(entity_id, &eval)));
            }
            let file_path: Option<String> = tx
                .query_row(
                    "SELECT file_path FROM books WHERE id = ?1",
                    params![entity_id],
                    |r| r.get(0),
                )
                .optional()?;
            let mut affected = AffectedIds::default();
            affected.book_ids.insert(entity_id.to_string());

            let mut book_collection_ids = BTreeSet::new();
            // Collect affected descendant IDs before deleting visible rows.
            for (sql, target) in [
                ("SELECT id FROM highlights WHERE book_id = ?1", "hl"),
                ("SELECT id FROM bookmarks WHERE book_id = ?1", "bm"),
                ("SELECT id FROM vocab_words WHERE book_id = ?1", "vw"),
                ("SELECT id FROM chats WHERE book_id = ?1", "ch"),
                (
                    "SELECT collection_id FROM collection_books WHERE book_id = ?1",
                    "col",
                ),
            ] {
                let mut stmt = tx.prepare(sql)?;
                let ids = stmt
                    .query_map(params![entity_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                match target {
                    "hl" => affected.highlight_ids.extend(ids),
                    "bm" => affected.bookmark_ids.extend(ids),
                    "vw" => affected.vocab_ids.extend(ids),
                    "ch" => affected.chat_ids.extend(ids),
                    "col" => {
                        book_collection_ids.extend(ids.iter().cloned());
                        affected.collection_ids.extend(ids);
                    }
                    _ => {}
                }
            }
            if has_sync_tables(tx) {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT collection_id FROM sync_collection_memberships WHERE book_id = ?1",
                )?;
                let sync_cols = stmt
                    .query_map(params![entity_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                book_collection_ids.extend(sync_cols);
            }

            ctx.record_book_deleted(tx, entity_id)?;
            tx.execute(
                "DELETE FROM chat_messages WHERE chat_id IN (SELECT id FROM chats WHERE book_id = ?1)",
                params![entity_id],
            )?;
            tx.execute("DELETE FROM chats WHERE book_id = ?1", params![entity_id])?;
            tx.execute(
                "DELETE FROM collection_books WHERE book_id = ?1",
                params![entity_id],
            )?;
            tx.execute(
                "DELETE FROM highlights WHERE book_id = ?1",
                params![entity_id],
            )?;
            tx.execute(
                "DELETE FROM bookmarks WHERE book_id = ?1",
                params![entity_id],
            )?;
            tx.execute(
                "DELETE FROM vocab_words WHERE book_id = ?1",
                params![entity_id],
            )?;
            tx.execute(
                "DELETE FROM book_settings WHERE book_id = ?1",
                params![entity_id],
            )?;
            tx.execute("DELETE FROM books WHERE id = ?1", params![entity_id])?;

            for col_id in &book_collection_ids {
                let pruned = prune_newly_suppressed_ancestors_on(tx, None, Some(col_id), None)?;
                affected.merge_from(&pruned.affected);
            }

            return Ok(TxOutcome::Deleted {
                affected,
                deleted_book_files: file_path
                    .map(|rel| vec![(entity_id.to_string(), rel)])
                    .unwrap_or_default(),
            });
        }

        let Some(eval) = evaluate_entity_survival_on(tx, entity_kind, entity_id)? else {
            return Ok(TxOutcome::NotFound);
        };
        if !eval.alive {
            return Ok(TxOutcome::NotFound);
        }
        if eval.state_token != expected_state_token {
            let fresh = build_entity_survival_view_on(tx, entity_kind, entity_id)?;
            return Ok(TxOutcome::Stale(fresh));
        }

        let mut affected = affected_for_entity(entity_kind, entity_id, eval.book_id.as_deref());
        let mut deleted_book_files = Vec::new();
        match entity_kind {
            "highlight" => {
                ctx.record_highlight_deleted(tx, entity_id)?;
                tx.execute("DELETE FROM highlights WHERE id = ?1", params![entity_id])?;
                let pruned =
                    prune_newly_suppressed_ancestors_on(tx, eval.book_id.as_deref(), None, None)?;
                affected.merge_from(&pruned.affected);
                deleted_book_files.extend(pruned.deleted_book_files);
            }
            "bookmark" => {
                ctx.record_bookmark_deleted(tx, entity_id)?;
                tx.execute("DELETE FROM bookmarks WHERE id = ?1", params![entity_id])?;
                let pruned =
                    prune_newly_suppressed_ancestors_on(tx, eval.book_id.as_deref(), None, None)?;
                affected.merge_from(&pruned.affected);
                deleted_book_files.extend(pruned.deleted_book_files);
            }
            "vocab_word" => {
                ctx.record_vocab_deleted(tx, entity_id)?;
                tx.execute("DELETE FROM vocab_words WHERE id = ?1", params![entity_id])?;
                let pruned =
                    prune_newly_suppressed_ancestors_on(tx, eval.book_id.as_deref(), None, None)?;
                affected.merge_from(&pruned.affected);
                deleted_book_files.extend(pruned.deleted_book_files);
            }
            "collection" => {
                let mut col_book_ids = BTreeSet::new();
                {
                    let mut stmt = tx.prepare(
                        "SELECT book_id FROM collection_books WHERE collection_id = ?1",
                    )?;
                    let book_ids = stmt
                        .query_map(params![entity_id], |r| r.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    col_book_ids.extend(book_ids);
                }
                if has_sync_tables(tx) {
                    let mut stmt = tx.prepare(
                        "SELECT DISTINCT book_id FROM sync_collection_memberships WHERE collection_id = ?1",
                    )?;
                    let sync_books = stmt
                        .query_map(params![entity_id], |r| r.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    col_book_ids.extend(sync_books);
                }
                affected.book_ids.extend(col_book_ids.iter().cloned());
                ctx.record_collection_deleted(tx, entity_id)?;
                tx.execute(
                    "DELETE FROM collection_books WHERE collection_id = ?1",
                    params![entity_id],
                )?;
                tx.execute("DELETE FROM collections WHERE id = ?1", params![entity_id])?;
                let col_book_vec: Vec<String> = col_book_ids.into_iter().collect();
                ensure_no_book_suppressed_by_collection_change_on(tx, &col_book_vec)?;
            }
            "chat" => {
                ctx.record_chat_deleted(tx, entity_id)?;
                tx.execute(
                    "DELETE FROM chat_messages WHERE chat_id = ?1",
                    params![entity_id],
                )?;
                tx.execute("DELETE FROM chats WHERE id = ?1", params![entity_id])?;
                let pruned =
                    prune_newly_suppressed_ancestors_on(tx, eval.book_id.as_deref(), None, None)?;
                affected.merge_from(&pruned.affected);
                deleted_book_files.extend(pruned.deleted_book_files);
            }
            other => {
                return Err(AppError::Other(format!(
                    "unsupported entity_kind for delete: {other}"
                )));
            }
        }

        Ok(TxOutcome::Deleted {
            affected,
            deleted_book_files,
        })
    })?;

    match outcome {
        TxOutcome::NotFound => Ok(EntitySurvivalActionResult {
            status: "not_found".to_string(),
            survival: None,
        }),
        TxOutcome::Stale(fresh) => Ok(EntitySurvivalActionResult {
            status: "stale".to_string(),
            survival: fresh,
        }),
        TxOutcome::Deleted {
            affected,
            deleted_book_files,
        } => {
            if entity_kind == "book" {
                remove_open_sessions_for_book(core, entity_id);
            }
            for (bid, _) in &deleted_book_files {
                remove_open_sessions_for_book(core, bid);
            }
            unlink_pruned_book_files_on_db(&core.db, &deleted_book_files);
            emit_affected_ids(core, &affected);
            Ok(EntitySurvivalActionResult {
                status: "deleted".to_string(),
                survival: None,
            })
        }
    }
}
