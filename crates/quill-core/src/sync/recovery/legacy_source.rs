//! Read-only legacy source abstraction, retired wire decoders, and strictly
//! local recovery evidence detection (#370 M5a).
//!
//! Never revives the retired legacy writer, never touches arbitrary paths read
//! from `.icloud_setting`, and never accesses any remote provider during local
//! detection.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::db::Db;
use crate::sync::device;
use crate::sync::format::{check_blob_payload_allowed, LibraryId, ObjectKey, Sha256Digest};
use crate::sync::identity::{load_local_state_opt_on, CaptureState};
use crate::sync::publish::load_active_destination;
use crate::sync::reconcile::{canonical_rel_path_key, is_safe_book_rel_path};

use super::{
    ensure_recovery_schema_ready_on, RecoveryError, RecoveryResult, RecoveryRunPhase,
    RECOVERY_RUNS_REL_DIR,
};

pub const LEGACY_SETTINGS_FILE: &str = ".icloud_setting";
pub const LEGACY_EVENT_SCHEMA_VERSION: u32 = 1;
pub const LEGACY_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Deterministic domain-separated SHA-256 hash of a legacy device identifier
/// (`device.json` UUID or legacy log filename stem) so portable migration
/// baselines and diagnostics never leak raw local device identities.
pub fn hash_legacy_device_id(raw_device_id: &str) -> Sha256Digest {
    let mut hasher = Sha256::new();
    hasher.update(b"quill-legacy-device-v1:");
    hasher.update(raw_device_id.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Sha256Digest::parse_canonical(&format!("sha256:{hex}")).expect("sha256 hex is canonical")
}

/// Retired `.icloud_setting` JSON shape (read-only inspection only).
///
/// The `data_dir` field is intentionally NEVER used as a filesystem path to
/// open or read; only whether a non-empty value was recorded is surfaced as
/// local evidence.
#[derive(Debug, Clone, Deserialize)]
struct LegacyIcloudSettingFile {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    data_dir: Option<String>,
}

/// Purely local evidence inspected without touching any remote provider or
/// injected legacy source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalRecoveryEvidence {
    pub has_legacy_icloud_setting: bool,
    pub legacy_icloud_setting_enabled: bool,
    pub legacy_icloud_setting_has_recorded_dir: bool,
    pub legacy_icloud_setting_malformed: bool,
    pub has_device_identity: bool,
    pub local_device_id_hash: Option<String>,
    pub legacy_replay_state_rows: usize,
    pub legacy_tombstone_rows: usize,
    pub legacy_pending_publish_rows: usize,
    pub rows_with_legacy_device_attribution: usize,
    pub total_local_books: usize,
    pub readable_local_books: usize,
    pub missing_local_book_ids: Vec<String>,
    pub invalid_local_book_ids: Vec<String>,
    pub missing_cover_book_ids: Vec<String>,
    pub capture_state: String,
    pub active_destination_library_id: Option<String>,
    pub dirty_revision_count: usize,
    pub established_baseline_count: usize,
    pub incomplete_recovery_run_ids: Vec<String>,
    pub needs_recovery_attention: bool,
}

/// Read `device.json` strictly read-only without creating a new file on disk.
pub(crate) fn read_existing_device_identity(data_dir: &Path) -> Option<device::DeviceIdentity> {
    let bytes = fs::read(device::DeviceIdentity::path(data_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Inspect local library evidence strictly inside `db.data_dir` and `quill.db`.
///
/// Guarantees:
/// - Zero provider calls and zero legacy source calls.
/// - Zero writes to SQLite or disk.
/// - Never opens, stats, or accesses any path read from `.icloud_setting`.
pub fn detect_local_evidence(db: &Db) -> RecoveryResult<LocalRecoveryEvidence> {
    let settings_path = db.data_dir.join(LEGACY_SETTINGS_FILE);
    let (
        has_legacy_icloud_setting,
        legacy_icloud_setting_enabled,
        legacy_icloud_setting_has_recorded_dir,
        legacy_icloud_setting_malformed,
    ) = match fs::read(&settings_path) {
        Ok(bytes) => match serde_json::from_slice::<LegacyIcloudSettingFile>(&bytes) {
            Ok(parsed) => (
                true,
                parsed.enabled,
                parsed
                    .data_dir
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                false,
            ),
            Err(_) => (true, false, false, true),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, false, false, false),
        Err(_) => (true, false, false, true),
    };

    let (has_device_identity, local_device_id_hash) =
        match read_existing_device_identity(&db.data_dir) {
        Some(identity) => (
            true,
            Some(hash_legacy_device_id(&identity.device_uuid).as_prefixed_str()),
        ),
        None => (false, None),
    };

    struct BookFileProbeRow {
        id: String,
        file_path: String,
        cover_path: Option<String>,
        has_cover_data: bool,
    }

    let (
        book_rows,
        legacy_replay_state_rows,
        legacy_tombstone_rows,
        legacy_pending_publish_rows,
        rows_with_legacy_device_attribution,
        capture_state,
        dirty_revision_count,
        established_baseline_count,
        mut incomplete_recovery_run_ids,
        terminal_db_runs,
    ) = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        ensure_recovery_schema_ready_on(&tx)?;

        let mut stmt = tx.prepare(
            "SELECT id, file_path, cover_path,
                    (cover_data IS NOT NULL AND LENGTH(cover_data) > 0)
             FROM books ORDER BY id ASC",
        )?;
        let books: Vec<BookFileProbeRow> = stmt
            .query_map([], |r| {
                Ok(BookFileProbeRow {
                    id: r.get(0)?,
                    file_path: r.get(1)?,
                    cover_path: r.get(2)?,
                    has_cover_data: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let replay_rows: i64 =
            tx.query_row("SELECT COUNT(*) FROM _replay_state", [], |r| r.get(0))?;
        let tombstone_rows: i64 =
            tx.query_row("SELECT COUNT(*) FROM _tombstones", [], |r| r.get(0))?;
        let pending_rows: i64 =
            tx.query_row("SELECT COUNT(*) FROM _pending_publish", [], |r| r.get(0))?;

        let mut legacy_attr_total: usize = 0;
        for table in [
            "books",
            "highlights",
            "vocab_words",
            "collections",
            "collection_books",
            "chats",
        ] {
            let count: i64 = tx.query_row(
                &format!(
                    "SELECT COUNT(*) FROM {table} WHERE updated_by_device IS NOT NULL AND updated_by_device != 'migration'"
                ),
                [],
                |r| r.get(0),
            )?;
            legacy_attr_total += usize::try_from(count).unwrap_or(0);
        }

        let capture = load_local_state_opt_on(&tx)?
            .map(|s| s.capture_state)
            .unwrap_or(CaptureState::Inactive);
        let dirty_count: i64 =
            tx.query_row("SELECT COUNT(*) FROM sync_dirty_revisions", [], |r| r.get(0))?;
        let baseline_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sync_migration_baselines",
            [],
            |r| r.get(0),
        )?;

        let mut run_stmt = tx.prepare(
            "SELECT run_id FROM sync_recovery_runs
             WHERE phase IN ('staging', 'rollback_verified', 'applying_files', 'db_committed', 'publishing', 'rolling_back')
             ORDER BY created_at ASC, run_id ASC",
        )?;
        let incomplete_runs: Vec<String> = run_stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(run_stmt);

        let mut term_stmt = tx.prepare(
            "SELECT run_id FROM sync_recovery_runs
             WHERE phase IN ('completed', 'rolled_back', 'cancelled')",
        )?;
        let terminal_db_runs: std::collections::BTreeSet<String> = term_stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        drop(term_stmt);

        tx.commit()?;
        (
            books,
            usize::try_from(replay_rows).unwrap_or(0),
            usize::try_from(tombstone_rows).unwrap_or(0),
            usize::try_from(pending_rows).unwrap_or(0),
            legacy_attr_total,
            capture,
            usize::try_from(dirty_count).unwrap_or(0),
            usize::try_from(baseline_count).unwrap_or(0),
            incomplete_runs,
            terminal_db_runs,
        )
    };

    // Also detect any disk journal for an interrupted run that crashed before
    // writing to SQLite (e.g. Staging / ApplyingFiles) OR during explicit
    // rollback (`RollingBack`, where SQLite restoration removes the run row!).
    let runs_dir = db.data_dir.join(RECOVERY_RUNS_REL_DIR);
    if let Ok(entries) = fs::read_dir(&runs_dir) {
        for entry in entries.flatten() {
            let journal_path = entry.path().join("journal.json");
            let Ok(bytes) = fs::read(&journal_path) else {
                continue;
            };
            let Ok(journal) = serde_json::from_slice::<super::executor::RecoveryJournal>(&bytes)
            else {
                continue;
            };
            let is_incomplete_disk = matches!(
                journal.phase,
                RecoveryRunPhase::Staging
                    | RecoveryRunPhase::RollbackVerified
                    | RecoveryRunPhase::ApplyingFiles
                    | RecoveryRunPhase::DbCommitted
                    | RecoveryRunPhase::Publishing
                    | RecoveryRunPhase::RollingBack
            );
            let superseded_by_terminal_db = journal.phase != RecoveryRunPhase::RollingBack
                && terminal_db_runs.contains(&journal.run_id);
            if is_incomplete_disk
                && !superseded_by_terminal_db
                && !incomplete_recovery_run_ids.contains(&journal.run_id)
            {
                incomplete_recovery_run_ids.push(journal.run_id);
            }
        }
    }
    incomplete_recovery_run_ids.sort();

    let active_destination_library_id = load_active_destination(db)?
        .map(|d| d.destination.library_id.as_str().to_string());

    let mut readable_local_books = 0usize;
    let mut missing_local_book_ids = Vec::new();
    let mut invalid_local_book_ids = Vec::new();
    let mut missing_cover_book_ids = Vec::new();

    for row in &book_rows {
        if !is_safe_book_rel_path(&row.file_path) {
            invalid_local_book_ids.push(row.id.clone());
        } else {
            let abs = db.data_dir.join(&row.file_path);
            match fs::symlink_metadata(&abs) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                    invalid_local_book_ids.push(row.id.clone());
                }
                Ok(meta) if meta.len() == 0 => {
                    invalid_local_book_ids.push(row.id.clone());
                }
                Ok(_) => {
                    if probe_non_database_readable_file(&abs) {
                        readable_local_books += 1;
                    } else {
                        invalid_local_book_ids.push(row.id.clone());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing_local_book_ids.push(row.id.clone());
                }
                Err(_) => {
                    invalid_local_book_ids.push(row.id.clone());
                }
            }
        }

        if !row.has_cover_data {
            let has_local_cover_file = row
                .cover_path
                .as_deref()
                .filter(|p| *p != "none" && is_safe_cover_rel_path(p))
                .map(|p| db.data_dir.join(p))
                .is_some_and(|abs| {
                    fs::symlink_metadata(&abs)
                        .ok()
                        .is_some_and(|m| !m.file_type().is_symlink() && m.is_file() && m.len() > 0)
                });
            if row
                .cover_path
                .as_deref()
                .is_some_and(|p| p != "none" && !p.is_empty())
                && !has_local_cover_file
            {
                missing_cover_book_ids.push(row.id.clone());
            }
        }
    }

    let needs_recovery_attention = legacy_icloud_setting_enabled
        || legacy_icloud_setting_malformed
        || !missing_local_book_ids.is_empty()
        || !invalid_local_book_ids.is_empty()
        || legacy_pending_publish_rows > 0
        || !incomplete_recovery_run_ids.is_empty();

    Ok(LocalRecoveryEvidence {
        has_legacy_icloud_setting,
        legacy_icloud_setting_enabled,
        legacy_icloud_setting_has_recorded_dir,
        legacy_icloud_setting_malformed,
        has_device_identity,
        local_device_id_hash,
        legacy_replay_state_rows,
        legacy_tombstone_rows,
        legacy_pending_publish_rows,
        rows_with_legacy_device_attribution,
        total_local_books: book_rows.len(),
        readable_local_books,
        missing_local_book_ids,
        invalid_local_book_ids,
        missing_cover_book_ids,
        capture_state: capture_state.as_str().to_string(),
        active_destination_library_id,
        dirty_revision_count,
        established_baseline_count,
        incomplete_recovery_run_ids,
        needs_recovery_attention,
    })
}

fn probe_non_database_readable_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 32];
    let Ok(n) = f.read(&mut header) else {
        return false;
    };
    if n == 0 {
        return false;
    }
    let sentinel = ObjectKey::blob(
        LibraryId::parse("probe").expect("static library id"),
        Sha256Digest::from_bytes(&header[..n]),
    );
    check_blob_payload_allowed(&sentinel, &header[..n]).is_ok()
}

pub(crate) fn is_safe_cover_rel_path(rel: &str) -> bool {
    let Some(name) = rel.strip_prefix("covers/") else {
        return false;
    };
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !Path::new(rel).is_absolute()
}

/// Validate a relative path within an injected legacy source (`books/<name>`,
/// `covers/<name>`, `logs/<name>`, `devices/<name>`, or `quill.db`).
pub fn validate_legacy_rel_path(rel: &str) -> RecoveryResult<()> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains('\\')
        || rel.contains("//")
        || rel.contains('\0')
    {
        return Err(RecoveryError::InvalidLegacyPath {
            path: rel.to_string(),
        });
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err(RecoveryError::InvalidLegacyPath {
            path: rel.to_string(),
        });
    }
    match parts.as_slice() {
        ["quill.db"] | ["quill.db-wal"] => Ok(()),
        ["books" | "covers" | "logs" | "devices", name] if !name.is_empty() => Ok(()),
        _ => Err(RecoveryError::InvalidLegacyPath {
            path: rel.to_string(),
        }),
    }
}

/// Availability of one entry observed inside an injected read-only legacy source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceFileAvailability {
    Readable,
    EvictedPlaceholder,
    Unavailable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDeviceFileEntry {
    pub device_id: String,
    pub rel_path: String,
    pub availability: SourceFileAvailability,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAssetFileEntry {
    pub rel_path: String,
    pub availability: SourceFileAvailability,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacySourceListing {
    pub snapshots: Vec<LegacyDeviceFileEntry>,
    pub logs: Vec<LegacyDeviceFileEntry>,
    pub devices: Vec<LegacyDeviceFileEntry>,
    pub books: Vec<LegacyAssetFileEntry>,
    pub covers: Vec<LegacyAssetFileEntry>,
    pub legacy_db: Option<SourceFileAvailability>,
    pub legacy_db_wal: Option<SourceFileAvailability>,
    pub listing_incomplete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceReadOutcome {
    Bytes(Vec<u8>),
    EvictedPlaceholder,
    Missing,
    Unavailable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceCopyOutcome {
    Copied {
        byte_length: u64,
        digest: Sha256Digest,
    },
    EvictedPlaceholder,
    Missing,
    Unavailable {
        reason: String,
    },
}

/// Strictly read-only interface to an explicitly selected legacy source
/// (fixture directory, simulator, or future coordinated adapter).
///
/// Implementations MUST NOT mutate, delete, or create files in the source.
pub trait LegacySource {
    /// Human-safe opaque source identifier (never written into portable
    /// baselines, wire objects, or I3 fixtures).
    fn source_label(&self) -> &str;

    /// Optional local filesystem root for directory-backed sources, used only
    /// locally to refuse aliasing the active library directory.
    fn source_root_path(&self) -> Option<&Path> {
        None
    }

    /// List legacy logs, snapshots, peer manifests, books, and covers.
    fn list_entries(&self) -> RecoveryResult<LegacySourceListing>;

    /// Read raw bytes of a validated relative path inside the legacy source.
    fn read_bytes(&self, rel_path: &str) -> RecoveryResult<SourceReadOutcome>;

    /// Stream-copy a validated relative asset into `dest`, returning exact
    /// byte length and SHA-256 digest.
    fn copy_asset_to_file(&self, rel_path: &str, dest: &Path) -> RecoveryResult<SourceCopyOutcome> {
        validate_legacy_rel_path(rel_path)?;
        match self.read_bytes(rel_path)? {
            SourceReadOutcome::Bytes(bytes) => {
                let mut out = File::create(dest)?;
                out.write_all(&bytes)?;
                out.flush()?;
                Ok(SourceCopyOutcome::Copied {
                    byte_length: bytes.len() as u64,
                    digest: Sha256Digest::from_bytes(&bytes),
                })
            }
            SourceReadOutcome::EvictedPlaceholder => Ok(SourceCopyOutcome::EvictedPlaceholder),
            SourceReadOutcome::Missing => Ok(SourceCopyOutcome::Missing),
            SourceReadOutcome::Unavailable { reason } => {
                Ok(SourceCopyOutcome::Unavailable { reason })
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Retired legacy wire formats (read-only deserialization matching commit 7c6a588)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyEvent {
    pub id: String,
    pub ts: i64,
    pub device: String,
    pub v: u32,
    #[serde(flatten)]
    pub body: LegacyEventBody,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum LegacyEventBody {
    #[serde(rename = "book.import")]
    BookImport(LegacyBookImportPayload),
    #[serde(rename = "book.delete")]
    BookDelete { id: String },
    #[serde(rename = "book.progress.set")]
    BookProgressSet {
        book: String,
        progress: i32,
        cfi: Option<String>,
    },
    #[serde(rename = "book.status.set")]
    BookStatusSet { book: String, status: String },
    #[serde(rename = "book.metadata.set")]
    BookMetadataSet {
        book: String,
        field: String,
        value: Value,
    },

    #[serde(rename = "highlight.add")]
    HighlightAdd(LegacyHighlightPayload),
    #[serde(rename = "highlight.delete")]
    HighlightDelete { id: String },
    #[serde(rename = "highlight.color.set")]
    HighlightColorSet { id: String, color: String },
    #[serde(rename = "highlight.note.set")]
    HighlightNoteSet { id: String, note: Option<String> },

    #[serde(rename = "bookmark.add")]
    BookmarkAdd(LegacyBookmarkPayload),
    #[serde(rename = "bookmark.delete")]
    BookmarkDelete { id: String },

    #[serde(rename = "vocab.add")]
    VocabAdd(LegacyVocabPayload),
    #[serde(rename = "vocab.mastery.set")]
    VocabMasterySet {
        id: String,
        mastery: String,
        next_review_at: Option<i64>,
        review_count: i64,
    },
    #[serde(rename = "vocab.delete")]
    VocabDelete { id: String },

    #[serde(rename = "translation.add")]
    TranslationAdd(LegacyTranslationPayload),
    #[serde(rename = "translation.delete")]
    TranslationDelete { id: String },

    #[serde(rename = "collection.create")]
    CollectionCreate {
        id: String,
        name: String,
        sort_order: i32,
    },
    #[serde(rename = "collection.rename")]
    CollectionRename { id: String, name: String },
    #[serde(rename = "collection.reorder")]
    CollectionReorder { id: String, sort_order: i32 },
    #[serde(rename = "collection.delete")]
    CollectionDelete { id: String },
    #[serde(rename = "collection.book.add")]
    CollectionBookAdd { collection: String, book: String },
    #[serde(rename = "collection.book.remove")]
    CollectionBookRemove { collection: String, book: String },

    #[serde(rename = "chat.create")]
    ChatCreate {
        id: String,
        book: String,
        title: String,
        model: Option<String>,
    },
    #[serde(rename = "chat.rename")]
    ChatRename { id: String, title: String },
    #[serde(rename = "chat.delete")]
    ChatDelete { id: String },
    #[serde(rename = "chat.message.add")]
    ChatMessageAdd(LegacyChatMessagePayload),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyBookImportPayload {
    pub id: String,
    pub title: String,
    pub author: String,
    pub description: Option<String>,
    pub cover_path: Option<String>,
    pub file_path: String,
    pub format: String,
    pub genre: Option<String>,
    pub pages: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyHighlightPayload {
    pub id: String,
    pub book_id: String,
    pub cfi_range: String,
    pub color: String,
    pub note: Option<String>,
    pub text_content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyBookmarkPayload {
    pub id: String,
    pub book_id: String,
    pub cfi: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyVocabPayload {
    pub id: String,
    pub book_id: String,
    pub word: String,
    pub definition: String,
    pub context_sentence: Option<String>,
    pub cfi: Option<String>,
    pub mastery: String,
    pub review_count: i64,
    pub next_review_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_explanation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyTranslationPayload {
    pub id: String,
    pub book_id: String,
    pub source_text: String,
    pub translated_text: String,
    pub target_language: String,
    pub cfi: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyChatMessagePayload {
    pub id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub context: Option<String>,
    pub metadata: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacySnapshot {
    pub v: u32,
    pub device: String,
    pub id: String,
    pub generated_at: i64,
    pub truncated_before: Option<String>,
    pub state: LegacySnapshotState,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacySnapshotState {
    #[serde(default)]
    pub books: BTreeMap<String, LegacyBookRow>,
    #[serde(default)]
    pub highlights: BTreeMap<String, LegacyHighlightRow>,
    #[serde(default)]
    pub bookmarks: BTreeMap<String, LegacyBookmarkRow>,
    #[serde(default)]
    pub vocab_words: BTreeMap<String, LegacyVocabRow>,
    #[serde(default)]
    pub collections: BTreeMap<String, LegacyCollectionRow>,
    #[serde(default)]
    pub collection_books: BTreeMap<String, LegacyCollectionBookRow>,
    #[serde(default)]
    pub chats: BTreeMap<String, LegacyChatRow>,
    #[serde(default)]
    pub chat_messages: BTreeMap<String, LegacyChatMessageRow>,
    #[serde(default)]
    pub tombstones: BTreeMap<String, Vec<LegacyTombstoneRow>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyBookRow {
    pub title: String,
    pub author: String,
    pub description: Option<String>,
    pub cover_path: Option<String>,
    pub file_path: String,
    pub genre: Option<String>,
    pub pages: Option<i64>,
    pub format: String,
    pub status: String,
    pub progress: i32,
    pub current_cfi: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_data: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyHighlightRow {
    pub book_id: String,
    pub cfi_range: String,
    pub color: String,
    pub note: Option<String>,
    pub text_content: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyBookmarkRow {
    pub book_id: String,
    pub cfi: String,
    pub label: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyVocabRow {
    pub book_id: String,
    pub word: String,
    pub definition: String,
    pub context_sentence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_explanation: Option<String>,
    pub cfi: Option<String>,
    pub mastery: String,
    pub review_count: i64,
    pub next_review_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyCollectionRow {
    pub name: String,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyCollectionBookRow {
    pub collection_id: String,
    pub book_id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyChatRow {
    pub book_id: String,
    pub title: String,
    pub model: Option<String>,
    pub pinned: bool,
    pub metadata: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyChatMessageRow {
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub context: Option<String>,
    pub metadata: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyTombstoneRow {
    pub id: String,
    pub ts: i64,
}

// -----------------------------------------------------------------------------
// DirectoryLegacySource (read-only local fixture/test directory implementation)
// -----------------------------------------------------------------------------

#[cfg(target_os = "macos")]
const SF_DATALESS: u32 = 0x4000_0000;

fn is_evicted_metadata(meta: &fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        use std::os::unix::fs::MetadataExt as _;
        meta.st_flags() & SF_DATALESS != 0 || (meta.blocks() == 0 && meta.len() > 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = meta;
        false
    }
}

fn strip_icloud_placeholder_name(name: &str) -> Option<&str> {
    let inner = name.strip_prefix('.')?.strip_suffix(".icloud")?;
    if inner.is_empty() {
        None
    } else {
        Some(inner)
    }
}

/// Strictly read-only directory-backed legacy source for local fixtures and
/// disposable test directories. Never reads `.icloud_setting` and never mutates
/// any file under `root`.
#[derive(Debug, Clone)]
pub struct DirectoryLegacySource {
    root: PathBuf,
    label: String,
}

impl DirectoryLegacySource {
    pub fn new(root: PathBuf, label: impl Into<String>) -> Self {
        Self {
            root,
            label: label.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Compute a deterministic SHA-256 fingerprint of every file currently under
    /// `root` (relative paths + exact raw bytes) so tests can assert originals
    /// remain completely untouched.
    pub fn original_tree_digest(&self) -> RecoveryResult<Sha256Digest> {
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        collect_tree_bytes(&self.root, &self.root, &mut entries)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut hasher = Sha256::new();
        for (rel, bytes) in entries {
            hasher.update((rel.len() as u64).to_be_bytes());
            hasher.update(rel.as_bytes());
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(&bytes);
        }
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?)
    }

    fn resolve_validated(&self, rel_path: &str) -> RecoveryResult<PathBuf> {
        validate_legacy_rel_path(rel_path)?;
        let root_meta = fs::symlink_metadata(&self.root)?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(RecoveryError::InvalidLegacyPath {
                path: format!("legacy root is a symlink or non-directory ({rel_path})"),
            });
        }
        let mut cur = self.root.clone();
        let parts: Vec<&str> = rel_path.split('/').collect();
        for dir_comp in &parts[..parts.len().saturating_sub(1)] {
            cur.push(dir_comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(RecoveryError::InvalidLegacyPath {
                            path: format!("symlinked or non-directory parent component in {rel_path}"),
                        });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(RecoveryError::Io(e)),
            }
        }
        Ok(self.root.join(rel_path))
    }

    fn icloud_placeholder_for(&self, rel_path: &str) -> Option<PathBuf> {
        let path = self.root.join(rel_path);
        let name = path.file_name()?.to_str()?;
        Some(path.with_file_name(format!(".{name}.icloud")))
    }
}

fn collect_tree_bytes(
    root: &Path,
    cur: &Path,
    out: &mut Vec<(String, Vec<u8>)>,
) -> RecoveryResult<()> {
    if !cur.exists() {
        return Ok(());
    }
    let mut children: Vec<PathBuf> = fs::read_dir(cur)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    children.sort();
    for path in children {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_tree_bytes(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, fs::read(&path)?));
        }
    }
    Ok(())
}

impl LegacySource for DirectoryLegacySource {
    fn source_label(&self) -> &str {
        &self.label
    }

    fn source_root_path(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn list_entries(&self) -> RecoveryResult<LegacySourceListing> {
        let mut listing = LegacySourceListing::default();
        match fs::symlink_metadata(&self.root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    listing.listing_incomplete =
                        Some("legacy source root is a symlink or non-directory".to_string());
                    return Ok(listing);
                }
            }
            Err(_) => {
                listing.listing_incomplete = Some("legacy source root does not exist".to_string());
                return Ok(listing);
            }
        }

        // Check optional pre-event-log `quill.db` and any `quill.db-wal` sidecar.
        for (file_name, placeholder_name, slot) in [
            ("quill.db", ".quill.db.icloud", &mut listing.legacy_db),
            (
                "quill.db-wal",
                ".quill.db-wal.icloud",
                &mut listing.legacy_db_wal,
            ),
        ] {
            let p = self.root.join(file_name);
            if let Ok(meta) = fs::symlink_metadata(&p) {
                *slot = Some(if meta.file_type().is_symlink() || !meta.is_file() {
                    SourceFileAvailability::Unavailable {
                        reason: format!("legacy {file_name} is not a regular file"),
                    }
                } else if is_evicted_metadata(&meta) {
                    SourceFileAvailability::EvictedPlaceholder
                } else {
                    SourceFileAvailability::Readable
                });
            } else if self.root.join(placeholder_name).exists() {
                *slot = Some(SourceFileAvailability::EvictedPlaceholder);
            }
        }

        // Scan `logs/`.
        let logs_dir = self.root.join("logs");
        if let Ok(logs_meta) = fs::symlink_metadata(&logs_dir) {
            if logs_meta.file_type().is_symlink() || !logs_meta.is_dir() {
                listing.listing_incomplete =
                    Some("legacy logs/ directory is a symlink or non-directory".to_string());
            } else {
                let mut snapshots_by_dev: BTreeMap<String, LegacyDeviceFileEntry> = BTreeMap::new();
                let mut logs_by_dev: BTreeMap<String, LegacyDeviceFileEntry> = BTreeMap::new();
                match fs::read_dir(&logs_dir) {
                    Ok(rd) => {
                        for entry in rd {
                            let Ok(entry) = entry else {
                                listing.listing_incomplete =
                                    Some("failed reading logs directory entry".to_string());
                                continue;
                            };
                            let name = entry.file_name().to_string_lossy().into_owned();
                            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                                continue;
                            };
                            let (logical_name, availability) =
                                if let Some(inner) = strip_icloud_placeholder_name(&name) {
                                    (inner.to_string(), SourceFileAvailability::EvictedPlaceholder)
                                } else if meta.file_type().is_symlink() || !meta.is_file() {
                                    (
                                        name,
                                        SourceFileAvailability::Unavailable {
                                            reason: "symlink or non-regular file rejected"
                                                .to_string(),
                                        },
                                    )
                                } else if is_evicted_metadata(&meta) {
                                    (name, SourceFileAvailability::EvictedPlaceholder)
                                } else {
                                    (name, SourceFileAvailability::Readable)
                                };

                            if let Some(dev) = logical_name.strip_suffix(".snapshot.json") {
                                if !dev.is_empty() && !dev.starts_with('.') {
                                    let rel_path = format!("logs/{logical_name}");
                                    let key = canonical_rel_path_key(&rel_path);
                                    if let Some(prev) = snapshots_by_dev.get_mut(&key) {
                                        if prev.rel_path != rel_path {
                                            prev.availability =
                                                SourceFileAvailability::Unavailable {
                                                    reason: format!(
                                                        "ambiguous case-colliding legacy snapshots: {} vs {}",
                                                        prev.rel_path, rel_path
                                                    ),
                                                };
                                        } else if prev.availability
                                            != SourceFileAvailability::Readable
                                            && availability == SourceFileAvailability::Readable
                                        {
                                            prev.availability = availability;
                                        }
                                    } else {
                                        snapshots_by_dev.insert(
                                            key,
                                            LegacyDeviceFileEntry {
                                                device_id: dev.to_string(),
                                                rel_path,
                                                availability,
                                            },
                                        );
                                    }
                                }
                            } else if let Some(dev) = logical_name.strip_suffix(".jsonl") {
                                if !dev.is_empty() && !dev.starts_with('.') {
                                    let rel_path = format!("logs/{logical_name}");
                                    let key = canonical_rel_path_key(&rel_path);
                                    if let Some(prev) = logs_by_dev.get_mut(&key) {
                                        if prev.rel_path != rel_path {
                                            prev.availability =
                                                SourceFileAvailability::Unavailable {
                                                    reason: format!(
                                                        "ambiguous case-colliding legacy logs: {} vs {}",
                                                        prev.rel_path, rel_path
                                                    ),
                                                };
                                        } else if prev.availability
                                            != SourceFileAvailability::Readable
                                            && availability == SourceFileAvailability::Readable
                                        {
                                            prev.availability = availability;
                                        }
                                    } else {
                                        logs_by_dev.insert(
                                            key,
                                            LegacyDeviceFileEntry {
                                                device_id: dev.to_string(),
                                                rel_path,
                                                availability,
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        listing.listing_incomplete = Some(format!("failed reading logs/: {e}"));
                    }
                }
                listing.snapshots = snapshots_by_dev.into_values().collect();
                listing.logs = logs_by_dev.into_values().collect();
            }
        }

        // Scan `devices/`.
        let devices_dir = self.root.join("devices");
        if let Ok(devs_meta) = fs::symlink_metadata(&devices_dir) {
            if devs_meta.file_type().is_symlink() || !devs_meta.is_dir() {
                listing.listing_incomplete =
                    Some("legacy devices/ directory is a symlink or non-directory".to_string());
            } else {
                let mut devs: BTreeMap<String, LegacyDeviceFileEntry> = BTreeMap::new();
                if let Ok(rd) = fs::read_dir(&devices_dir) {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                            continue;
                        };
                        let (logical_name, availability) =
                            if let Some(inner) = strip_icloud_placeholder_name(&name) {
                                (inner.to_string(), SourceFileAvailability::EvictedPlaceholder)
                            } else if meta.file_type().is_symlink() || !meta.is_file() {
                                (
                                    name,
                                    SourceFileAvailability::Unavailable {
                                        reason: "symlink or non-regular file rejected".to_string(),
                                    },
                                )
                            } else if is_evicted_metadata(&meta) {
                                (name, SourceFileAvailability::EvictedPlaceholder)
                            } else {
                                (name, SourceFileAvailability::Readable)
                            };
                        if let Some(dev) = logical_name.strip_suffix(".json") {
                            if !dev.is_empty() && !dev.starts_with('.') {
                                let rel_path = format!("devices/{logical_name}");
                                let key = canonical_rel_path_key(&rel_path);
                                if let Some(prev) = devs.get_mut(&key) {
                                    if prev.rel_path != rel_path {
                                        prev.availability = SourceFileAvailability::Unavailable {
                                            reason: format!(
                                                "ambiguous case-colliding device manifests: {} vs {}",
                                                prev.rel_path, rel_path
                                            ),
                                        };
                                    }
                                } else {
                                    devs.insert(
                                        key,
                                        LegacyDeviceFileEntry {
                                            device_id: dev.to_string(),
                                            rel_path,
                                            availability,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
                listing.devices = devs.into_values().collect();
            }
        }

        // Scan `books/` and `covers/`.
        for (subdir, target) in [
            ("books", &mut listing.books),
            ("covers", &mut listing.covers),
        ] {
            let dir = self.root.join(subdir);
            let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                listing.listing_incomplete = Some(format!(
                    "legacy {subdir}/ directory is a symlink or non-directory"
                ));
                continue;
            }
            let mut by_key: BTreeMap<String, LegacyAssetFileEntry> = BTreeMap::new();
            match fs::read_dir(&dir) {
                Ok(rd) => {
                    for entry in rd {
                        let Ok(entry) = entry else {
                            listing.listing_incomplete =
                                Some(format!("failed reading {subdir}/ directory entry"));
                            continue;
                        };
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                            continue;
                        };
                        let (logical_name, availability) =
                            if let Some(inner) = strip_icloud_placeholder_name(&name) {
                                (inner.to_string(), SourceFileAvailability::EvictedPlaceholder)
                            } else if name.starts_with('.') {
                                continue;
                            } else if meta.file_type().is_symlink() || !meta.is_file() {
                                (
                                    name,
                                    SourceFileAvailability::Unavailable {
                                        reason: "symlink or non-regular file rejected".to_string(),
                                    },
                                )
                            } else if is_evicted_metadata(&meta) {
                                (name, SourceFileAvailability::EvictedPlaceholder)
                            } else {
                                (name, SourceFileAvailability::Readable)
                            };
                        let rel_path = format!("{subdir}/{logical_name}");
                        let key = canonical_rel_path_key(&rel_path);
                        if let Some(prev) = by_key.get_mut(&key) {
                            if prev.rel_path != rel_path {
                                prev.availability = SourceFileAvailability::Unavailable {
                                    reason: format!(
                                        "ambiguous case-colliding legacy assets: {} vs {}",
                                        prev.rel_path, rel_path
                                    ),
                                };
                            } else if prev.availability != SourceFileAvailability::Readable
                                && availability == SourceFileAvailability::Readable
                            {
                                prev.availability = availability;
                            }
                        } else {
                            by_key.insert(
                                key,
                                LegacyAssetFileEntry {
                                    rel_path,
                                    availability,
                                },
                            );
                        }
                    }
                }
                Err(e) => {
                    listing.listing_incomplete = Some(format!("failed reading {subdir}/: {e}"));
                }
            }
            *target = by_key.into_values().collect();
        }

        Ok(listing)
    }

    fn read_bytes(&self, rel_path: &str) -> RecoveryResult<SourceReadOutcome> {
        let abs = self.resolve_validated(rel_path)?;
        match fs::symlink_metadata(&abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Ok(SourceReadOutcome::Unavailable {
                        reason: format!("legacy path {rel_path} is not a regular file"),
                    });
                }
                if is_evicted_metadata(&meta) {
                    return Ok(SourceReadOutcome::EvictedPlaceholder);
                }
                Ok(SourceReadOutcome::Bytes(fs::read(&abs)?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self
                    .icloud_placeholder_for(rel_path)
                    .is_some_and(|p| p.exists())
                {
                    Ok(SourceReadOutcome::EvictedPlaceholder)
                } else {
                    Ok(SourceReadOutcome::Missing)
                }
            }
            Err(e) => Ok(SourceReadOutcome::Unavailable {
                reason: format!("failed to stat {rel_path}: {e}"),
            }),
        }
    }

    fn copy_asset_to_file(&self, rel_path: &str, dest: &Path) -> RecoveryResult<SourceCopyOutcome> {
        let abs = self.resolve_validated(rel_path)?;
        match fs::symlink_metadata(&abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Ok(SourceCopyOutcome::Unavailable {
                        reason: format!("legacy path {rel_path} is not a regular file"),
                    });
                }
                if is_evicted_metadata(&meta) {
                    return Ok(SourceCopyOutcome::EvictedPlaceholder);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self
                    .icloud_placeholder_for(rel_path)
                    .is_some_and(|p| p.exists())
                {
                    return Ok(SourceCopyOutcome::EvictedPlaceholder);
                }
                return Ok(SourceCopyOutcome::Missing);
            }
            Err(e) => {
                return Ok(SourceCopyOutcome::Unavailable {
                    reason: format!("failed to stat {rel_path}: {e}"),
                });
            }
        }

        let mut input = File::open(&abs)?;
        let mut output = File::create(dest)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
        let mut total = 0u64;
        let copy_res: RecoveryResult<()> = (|| {
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
                total = total
                    .checked_add(n as u64)
                    .ok_or_else(|| RecoveryError::CorruptState("asset size overflow".into()))?;
            }
            output.flush()?;
            Ok(())
        })();
        if let Err(err) = copy_res {
            drop(output);
            let _ = fs::remove_file(dest);
            return Err(err);
        }
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Ok(SourceCopyOutcome::Copied {
            byte_length: total,
            digest: Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?,
        })
    }
}

// -----------------------------------------------------------------------------
// SimulatedLegacySource (deterministic in-memory read-only source + fault hooks)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulatedLegacyEntry {
    Bytes(Vec<u8>),
    EvictedPlaceholder,
    Unavailable(String),
}

/// Deterministic in-memory read-only legacy source for tests and portable I3
/// fixture execution. Supports simulating evicted placeholders, delayed
/// materialization, truncated/corrupt logs, incomplete listings, and subsequent
/// legacy writes after a migration baseline has been established.
#[derive(Debug, Clone, Default)]
pub struct SimulatedLegacySource {
    label: String,
    entries: BTreeMap<String, SimulatedLegacyEntry>,
    listing_incomplete: Option<String>,
}

impl SimulatedLegacySource {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            entries: BTreeMap::new(),
            listing_incomplete: None,
        }
    }

    pub fn insert_bytes(
        &mut self,
        rel_path: impl Into<String>,
        bytes: Vec<u8>,
    ) -> RecoveryResult<()> {
        let rel = rel_path.into();
        validate_legacy_rel_path(&rel)?;
        self.entries.insert(rel, SimulatedLegacyEntry::Bytes(bytes));
        Ok(())
    }

    pub fn insert_snapshot(&mut self, device_id: &str, snap: &LegacySnapshot) -> RecoveryResult<()> {
        let bytes = serde_json::to_vec(snap)
            .map_err(|e| RecoveryError::CorruptState(format!("encode legacy snapshot: {e}")))?;
        self.insert_bytes(format!("logs/{device_id}.snapshot.json"), bytes)
    }

    pub fn insert_log_events(&mut self, device_id: &str, events: &[LegacyEvent]) -> RecoveryResult<()> {
        let mut buf = Vec::new();
        for ev in events {
            let line = serde_json::to_vec(ev)
                .map_err(|e| RecoveryError::CorruptState(format!("encode legacy event: {e}")))?;
            buf.extend_from_slice(&line);
            buf.push(b'\n');
        }
        self.insert_bytes(format!("logs/{device_id}.jsonl"), buf)
    }

    pub fn append_log_events(&mut self, device_id: &str, events: &[LegacyEvent]) -> RecoveryResult<()> {
        let rel = format!("logs/{device_id}.jsonl");
        let mut buf = match self.entries.get(&rel) {
            Some(SimulatedLegacyEntry::Bytes(existing)) => existing.clone(),
            _ => Vec::new(),
        };
        for ev in events {
            let line = serde_json::to_vec(ev)
                .map_err(|e| RecoveryError::CorruptState(format!("encode legacy event: {e}")))?;
            buf.extend_from_slice(&line);
            buf.push(b'\n');
        }
        self.insert_bytes(rel, buf)
    }

    pub fn mark_evicted(&mut self, rel_path: impl Into<String>) -> RecoveryResult<()> {
        let rel = rel_path.into();
        validate_legacy_rel_path(&rel)?;
        self.entries
            .insert(rel, SimulatedLegacyEntry::EvictedPlaceholder);
        Ok(())
    }

    pub fn mark_unavailable(
        &mut self,
        rel_path: impl Into<String>,
        reason: impl Into<String>,
    ) -> RecoveryResult<()> {
        let rel = rel_path.into();
        validate_legacy_rel_path(&rel)?;
        self.entries
            .insert(rel, SimulatedLegacyEntry::Unavailable(reason.into()));
        Ok(())
    }

    pub fn remove_entry(&mut self, rel_path: &str) -> bool {
        self.entries.remove(rel_path).is_some()
    }

    pub fn set_listing_incomplete(&mut self, reason: Option<String>) {
        self.listing_incomplete = reason;
    }

    /// Deterministic digest over all stored entries and states so tests can
    /// prove preview, cancellation, failure, and successful migration never
    /// mutate legacy originals.
    pub fn original_fingerprint(&self) -> Sha256Digest {
        let mut hasher = Sha256::new();
        for (rel, entry) in &self.entries {
            hasher.update((rel.len() as u64).to_be_bytes());
            hasher.update(rel.as_bytes());
            match entry {
                SimulatedLegacyEntry::Bytes(b) => {
                    hasher.update(b"B");
                    hasher.update((b.len() as u64).to_be_bytes());
                    hasher.update(b);
                }
                SimulatedLegacyEntry::EvictedPlaceholder => {
                    hasher.update(b"E");
                }
                SimulatedLegacyEntry::Unavailable(r) => {
                    hasher.update(b"U");
                    hasher.update((r.len() as u64).to_be_bytes());
                    hasher.update(r.as_bytes());
                }
            }
        }
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Sha256Digest::parse_canonical(&format!("sha256:{hex}")).expect("sha256 hex is canonical")
    }
}

impl LegacySource for SimulatedLegacySource {
    fn source_label(&self) -> &str {
        &self.label
    }

    fn list_entries(&self) -> RecoveryResult<LegacySourceListing> {
        let mut listing = LegacySourceListing {
            listing_incomplete: self.listing_incomplete.clone(),
            ..Default::default()
        };
        for (rel, entry) in &self.entries {
            let availability = match entry {
                SimulatedLegacyEntry::Bytes(_) => SourceFileAvailability::Readable,
                SimulatedLegacyEntry::EvictedPlaceholder => {
                    SourceFileAvailability::EvictedPlaceholder
                }
                SimulatedLegacyEntry::Unavailable(reason) => SourceFileAvailability::Unavailable {
                    reason: reason.clone(),
                },
            };
            if rel == "quill.db" {
                listing.legacy_db = Some(availability);
            } else if rel == "quill.db-wal" {
                listing.legacy_db_wal = Some(availability);
            } else if let Some(name) = rel.strip_prefix("logs/") {
                if let Some(dev) = name.strip_suffix(".snapshot.json") {
                    listing.snapshots.push(LegacyDeviceFileEntry {
                        device_id: dev.to_string(),
                        rel_path: rel.clone(),
                        availability,
                    });
                } else if let Some(dev) = name.strip_suffix(".jsonl") {
                    listing.logs.push(LegacyDeviceFileEntry {
                        device_id: dev.to_string(),
                        rel_path: rel.clone(),
                        availability,
                    });
                }
            } else if let Some(name) = rel.strip_prefix("devices/") {
                if let Some(dev) = name.strip_suffix(".json") {
                    listing.devices.push(LegacyDeviceFileEntry {
                        device_id: dev.to_string(),
                        rel_path: rel.clone(),
                        availability,
                    });
                }
            } else if rel.starts_with("books/") {
                listing.books.push(LegacyAssetFileEntry {
                    rel_path: rel.clone(),
                    availability,
                });
            } else if rel.starts_with("covers/") {
                listing.covers.push(LegacyAssetFileEntry {
                    rel_path: rel.clone(),
                    availability,
                });
            }
        }
        Ok(listing)
    }

    fn read_bytes(&self, rel_path: &str) -> RecoveryResult<SourceReadOutcome> {
        validate_legacy_rel_path(rel_path)?;
        Ok(match self.entries.get(rel_path) {
            Some(SimulatedLegacyEntry::Bytes(b)) => SourceReadOutcome::Bytes(b.clone()),
            Some(SimulatedLegacyEntry::EvictedPlaceholder) => SourceReadOutcome::EvictedPlaceholder,
            Some(SimulatedLegacyEntry::Unavailable(reason)) => SourceReadOutcome::Unavailable {
                reason: reason.clone(),
            },
            None => SourceReadOutcome::Missing,
        })
    }
}
