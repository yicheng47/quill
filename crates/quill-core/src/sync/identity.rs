//! Replica writer identity, backup-excluded installation token, and lossless
//! writer rotation (#370 M3a).
//!
//! Each SQLite library gets its own `writer_id` (separate from `device.json`)
//! paired with a local installation token file (`.sync-install-token`) marked
//! excluded from backup. Restoring a database from backup or cloning it onto
//! another install yields a missing or mismatched token, triggering a safe
//! writer rotation that reissues unpublished revisions under a fresh writer
//! UUID while preserving their original published causal bases.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use uuid::Uuid;

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::sync::merge::{
    AuthoringPair, BookRecord, BookmarkRecord, ChatMessageRecord, ChatRecord,
    CollectionMembershipRecord, CollectionRecord, FieldRegister, HighlightRecord, LifecycleState,
    ReadingStateRecord, SyncDomain, VersionVector, VocabWordRecord, WriterId,
};

pub const INSTALL_TOKEN_FILE: &str = ".sync-install-token";
pub const SYNC_SCHEMA_VERSION: i64 = 15;

#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_XATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";

// Binary plist encoding of the string "com.apple.backupd", matching what
// `CFURLSetResourcePropertyForKey(..., kCFURLIsExcludedFromBackupKey, true)`
// and `tmutil addexclusion` write.
#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_BPLIST: &[u8] = &[
    0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0x5f, 0x10, 0x11, 0x63, 0x6f, 0x6d, 0x2e, 0x61,
    0x70, 0x70, 0x6c, 0x65, 0x2e, 0x62, 0x61, 0x63, 0x6b, 0x75, 0x70, 0x64, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c,
];

/// Local history capture lifecycle state stored in `sync_local_state`.
///
/// Separate from destination/provider binding:
/// - `Inactive`: never-linked local-only library (no sync capture).
/// - `Capturing`: initial capture in progress; interleaved edits are captured.
/// - `Active`: actively recording all local edits and deletions.
/// - `Disconnected`: previously linked library currently offline; continues
///   recording all edits and deletions so reconnect reconciles them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureState {
    Inactive,
    Capturing,
    Active,
    Disconnected,
}

impl CaptureState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Capturing => "capturing",
            Self::Active => "active",
            Self::Disconnected => "disconnected",
        }
    }

    pub fn parse(raw: &str) -> AppResult<Self> {
        match raw {
            "inactive" => Ok(Self::Inactive),
            "capturing" => Ok(Self::Capturing),
            "active" => Ok(Self::Active),
            "disconnected" => Ok(Self::Disconnected),
            other => Err(AppError::Other(format!(
                "invalid sync capture_state: {other}"
            ))),
        }
    }

    pub fn is_recording(&self) -> bool {
        matches!(self, Self::Capturing | Self::Active | Self::Disconnected)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSyncState {
    pub writer_id: WriterId,
    pub counter: u64,
    pub revision_seq: u64,
    pub install_token: String,
    pub capture_state: CaptureState,
    pub writer_generation: u64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WriteIdentityGuard {
    pub expected_install_token: String,
}

pub fn install_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(INSTALL_TOKEN_FILE)
}

pub fn read_install_token(data_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(install_token_path(data_dir)).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Uuid::parse_str(trimmed).ok().map(|u| u.hyphenated().to_string())
}

#[cfg(target_os = "macos")]
fn mark_excluded_from_backup(path: &Path) -> AppResult<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| AppError::Other("install token path contains NUL".into()))?;
    let c_name = CString::new(BACKUP_EXCLUDE_XATTR).expect("static xattr name");
    // SAFETY: `c_path` and `c_name` are valid NUL-terminated strings and
    // `BACKUP_EXCLUDE_BPLIST` is a valid constant byte slice for the call.
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            BACKUP_EXCLUDE_BPLIST.as_ptr().cast(),
            BACKUP_EXCLUDE_BPLIST.len(),
            0,
            0,
        )
    };
    if rc != 0 {
        return Err(AppError::Io(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn mark_excluded_from_backup(_path: &Path) -> AppResult<()> {
    Ok(())
}

/// Check whether `path` carries the macOS Time Machine backup exclusion xattr.
#[cfg(target_os = "macos")]
pub fn is_excluded_from_backup(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let c_name = CString::new(BACKUP_EXCLUDE_XATTR).expect("static xattr name");
    let mut buf = [0u8; 128];
    // SAFETY: `c_path` and `c_name` are NUL-terminated; `buf` is writable for `buf.len()` bytes.
    let len = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    len == BACKUP_EXCLUDE_BPLIST.len() as isize && &buf[..len as usize] == BACKUP_EXCLUDE_BPLIST
}

fn write_install_token_temp(data_dir: &Path, token: &str) -> AppResult<PathBuf> {
    fs::create_dir_all(data_dir)?;
    let tmp_path = data_dir.join(format!("{INSTALL_TOKEN_FILE}.{}.tmp", Uuid::new_v4()));
    let write_res: AppResult<()> = (|| {
        fs::write(&tmp_path, format!("{token}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        mark_excluded_from_backup(&tmp_path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(tmp_path)
}

fn commit_install_token_temp(tmp_path: &Path, data_dir: &Path) -> AppResult<()> {
    let dest = install_token_path(data_dir);
    if let Err(e) = fs::rename(tmp_path, &dest) {
        let _ = fs::remove_file(tmp_path);
        return Err(e.into());
    }
    Ok(())
}

/// Verify that the database has applied migration 015 before any write or
/// identity check. Read-only queries do not call this, keeping pre-upgrade
/// read-only MCP intact while preventing partial writes on pre-upgrade DBs.
pub(crate) fn ensure_sync_schema_ready_on(conn: &Connection) -> AppResult<()> {
    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if version < SYNC_SCHEMA_VERSION {
        return Err(AppError::Other(format!(
            "Library database schema v{version} requires upgrade to v{SYNC_SCHEMA_VERSION}; \
             launch Quill desktop once to migrate before writing"
        )));
    }
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_local_state')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return Err(AppError::Other(
            "Library database is missing sync_local_state table; launch Quill desktop to repair"
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn load_local_state_opt_on(conn: &Connection) -> AppResult<Option<LocalSyncState>> {
    conn.query_row(
        "SELECT writer_id, counter, revision_seq, install_token, capture_state, writer_generation, updated_at
         FROM sync_local_state WHERE id = 1",
        [],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        },
    )
    .optional()?
    .map(
        |(writer_raw, counter, revision_seq, install_token, capture_raw, writer_gen, updated_at)| {
            let writer_id = WriterId::parse(&writer_raw)
                .map_err(|e| AppError::Other(format!("corrupt sync writer_id: {e}")))?;
            let capture_state = CaptureState::parse(&capture_raw)?;
            Ok(LocalSyncState {
                writer_id,
                counter: u64::try_from(counter)
                    .map_err(|_| AppError::Other("negative sync counter".into()))?,
                revision_seq: u64::try_from(revision_seq)
                    .map_err(|_| AppError::Other("negative sync revision_seq".into()))?,
                install_token,
                capture_state,
                writer_generation: u64::try_from(writer_gen)
                    .map_err(|_| AppError::Other("invalid sync writer_generation".into()))?,
                updated_at,
            })
        },
    )
    .transpose()
}

/// Read the current local sync state without mutating the database or token.
pub fn load_local_state(db: &Db) -> AppResult<LocalSyncState> {
    let conn = db.reader();
    ensure_sync_schema_ready_on(&conn)?;
    load_local_state_opt_on(&conn)?
        .ok_or_else(|| AppError::Other("sync_local_state is not initialized".into()))
}

fn has_any_sync_entity_rows(tx: &Transaction<'_>) -> AppResult<bool> {
    for table in [
        "sync_books",
        "sync_reading_states",
        "sync_highlights",
        "sync_bookmarks",
        "sync_vocab_words",
        "sync_collections",
        "sync_collection_memberships",
        "sync_chats",
        "sync_chat_messages",
        "sync_dirty_revisions",
    ] {
        let exists: bool = tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
            [],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(true);
        }
    }
    Ok(false)
}

enum IdentityTxOutcome {
    Committed(LocalSyncState),
    Retry,
}

/// Ensure this replica has a valid writer UUID paired with its backup-excluded
/// local installation token.
///
/// - On a fresh or newly upgraded v15 database with no sync rows, mints the
///   initial writer UUID and installation token (`capture_state = Inactive`).
/// - When the token file is missing/mismatched or `sync_local_state` is missing
///   on a populated sync database, atomically rotates to a fresh writer UUID,
///   reissuing all unpublished dirty revisions while preserving their original
///   published causal bases.
pub fn ensure_or_rotate_identity(db: &Db) -> AppResult<LocalSyncState> {
    for attempt in 0..4 {
        let (existing, disk_token) = {
            let conn = db.reader();
            ensure_sync_schema_ready_on(&conn)?;
            let existing = load_local_state_opt_on(&conn)?;
            drop(conn);
            let disk_token = read_install_token(&db.data_dir);
            (existing, disk_token)
        };

        if let Some(ref state) = existing {
            if disk_token.as_deref() == Some(state.install_token.as_str()) {
                return Ok(state.clone());
            }
        }

        let observed_db_token = existing.as_ref().map(|s| s.install_token.clone());
        let old_writer = existing.as_ref().map(|s| s.writer_id);
        let mut new_writer = WriterId::from_uuid(Uuid::new_v4());
        while Some(new_writer) == old_writer {
            new_writer = WriterId::from_uuid(Uuid::new_v4());
        }
        let new_token = Uuid::new_v4().hyphenated().to_string();

        // Write and tag the temporary token file outside SQLite's write lock.
        let tmp_path = write_install_token_temp(&db.data_dir, &new_token)?;
        let now = chrono::Utc::now().timestamp_millis();

        let tx_result = db.with_tx(|tx| {
            ensure_sync_schema_ready_on(tx)?;
            let current = load_local_state_opt_on(tx)?;
            let current_token = current.as_ref().map(|s| s.install_token.as_str());
            if current_token != observed_db_token.as_deref() {
                return Ok(IdentityTxOutcome::Retry);
            }

            if current.is_none() && !has_any_sync_entity_rows(tx)? {
                tx.execute(
                    "INSERT INTO sync_local_state
                       (id, writer_id, counter, revision_seq, install_token, capture_state, writer_generation, updated_at)
                     VALUES (1, ?1, 0, 0, ?2, 'inactive', 1, ?3)",
                    params![new_writer.to_string(), new_token, now],
                )?;
                return Ok(IdentityTxOutcome::Committed(LocalSyncState {
                    writer_id: new_writer,
                    counter: 0,
                    revision_seq: 0,
                    install_token: new_token.clone(),
                    capture_state: CaptureState::Inactive,
                    writer_generation: 1,
                    updated_at: now,
                }));
            }

            let rotated = rotate_writer_in_tx(tx, current.as_ref(), new_writer, &new_token, now)?;
            Ok(IdentityTxOutcome::Committed(rotated))
        });

        match tx_result {
            Ok(IdentityTxOutcome::Committed(state)) => {
                commit_install_token_temp(&tmp_path, &db.data_dir)?;
                return Ok(state);
            }
            Ok(IdentityTxOutcome::Retry) => {
                let _ = fs::remove_file(&tmp_path);
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
        }
    }

    Err(AppError::Other(
        "sync identity rotation contended across concurrent processes".into(),
    ))
}

/// Explicitly rotate the replica's writer UUID and installation token (for
/// local reset, restore handling, and testing), reissuing all unpublished
/// revisions under the fresh writer while preserving their causal bases.
pub fn rotate_writer_identity(db: &Db) -> AppResult<LocalSyncState> {
    let (state, ()) = rotate_writer_identity_with(db, None, |_tx, _state, _old_writer, _now| Ok(()))?;
    Ok(state)
}

/// Atomically rotate the replica's writer UUID and backup-excluded installation
/// token while running `after_rotate` inside the SAME `BEGIN IMMEDIATE`
/// transaction (for example abandoning a conflicted staged generation and
/// merging a verified remote fork branch before committing).
///
/// When `expected_old_writer` is `Some(w)`, fails closed if another concurrent
/// process already rotated the writer away from `w`.
pub(crate) fn rotate_writer_identity_with<T, F>(
    db: &Db,
    expected_old_writer: Option<WriterId>,
    after_rotate: F,
) -> AppResult<(LocalSyncState, T)>
where
    F: FnOnce(&Transaction<'_>, &LocalSyncState, Option<WriterId>, i64) -> AppResult<T>,
{
    let existing = {
        let conn = db.reader();
        ensure_sync_schema_ready_on(&conn)?;
        load_local_state_opt_on(&conn)?
    };
    let old_writer = existing.as_ref().map(|s| s.writer_id);
    if let Some(expected) = expected_old_writer {
        if old_writer != Some(expected) {
            return Err(AppError::Other(format!(
                "concurrent writer rotation detected: expected {expected}, found {old_writer:?}"
            )));
        }
    }
    let mut new_writer = WriterId::from_uuid(Uuid::new_v4());
    while Some(new_writer) == old_writer {
        new_writer = WriterId::from_uuid(Uuid::new_v4());
    }
    let new_token = Uuid::new_v4().hyphenated().to_string();
    let tmp_path = write_install_token_temp(&db.data_dir, &new_token)?;
    let now = chrono::Utc::now().timestamp_millis();

    let tx_res = db.with_tx(|tx| {
        ensure_sync_schema_ready_on(tx)?;
        let current = load_local_state_opt_on(tx)?;
        let current_writer = current.as_ref().map(|s| s.writer_id);
        if let Some(expected) = expected_old_writer {
            if current_writer != Some(expected) {
                return Err(AppError::Other(format!(
                    "concurrent writer rotation detected: expected {expected}, found {current_writer:?}"
                )));
            }
        }
        let mut chosen_writer = new_writer;
        while current_writer == Some(chosen_writer) {
            chosen_writer = WriterId::from_uuid(Uuid::new_v4());
        }
        let rotated = rotate_writer_in_tx(tx, current.as_ref(), chosen_writer, &new_token, now)?;
        let extra = after_rotate(tx, &rotated, current_writer, now)?;
        Ok((rotated, extra))
    });

    match tx_res {
        Ok(res) => {
            commit_install_token_temp(&tmp_path, &db.data_dir)?;
            Ok(res)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

/// Fast pre-write guard run outside SQLite's write lock before synced writes.
///
/// Verifies migration 015 is present (preventing partial writes on pre-upgrade
/// databases) and ensures the local installation token matches SQLite (rotating
/// safely if missing or mismatched).
pub(crate) fn prepare_write_guard(db: &Db) -> AppResult<WriteIdentityGuard> {
    let state = ensure_or_rotate_identity(db)?;
    Ok(WriteIdentityGuard {
        expected_install_token: state.install_token,
    })
}

// -----------------------------------------------------------------------------
// In-transaction lossless writer rotation
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RawDirtyRow {
    domain: SyncDomain,
    entity_id: String,
    secondary_id: String,
    field: String,
    writer_id: WriterId,
    counter: u64,
    revision_seq: u64,
    base_supersedes: VersionVector,
    unpublished_review_delta: u64,
}

#[derive(Debug, Clone)]
struct ReissuedFieldInfo {
    old_writer: WriterId,
    old_counter: u64,
    new_counter: u64,
    base_supersedes: VersionVector,
}

#[derive(Debug, Clone)]
struct ReissuedReviewInfo {
    old_writer: WriterId,
    published_old_count: u64,
    moved_new_count: u64,
}

fn parse_domain(raw: &str) -> AppResult<SyncDomain> {
    match raw {
        "books" => Ok(SyncDomain::Books),
        "reading_states" => Ok(SyncDomain::ReadingStates),
        "highlights" => Ok(SyncDomain::Highlights),
        "bookmarks" => Ok(SyncDomain::Bookmarks),
        "vocab_words" => Ok(SyncDomain::VocabWords),
        "collections" => Ok(SyncDomain::Collections),
        "collection_memberships" => Ok(SyncDomain::CollectionMemberships),
        "chats" => Ok(SyncDomain::Chats),
        "chat_messages" => Ok(SyncDomain::ChatMessages),
        other => Err(AppError::Other(format!("unknown sync domain: {other}"))),
    }
}

fn domain_as_str(domain: SyncDomain) -> &'static str {
    match domain {
        SyncDomain::Books => "books",
        SyncDomain::ReadingStates => "reading_states",
        SyncDomain::Highlights => "highlights",
        SyncDomain::Bookmarks => "bookmarks",
        SyncDomain::VocabWords => "vocab_words",
        SyncDomain::Collections => "collections",
        SyncDomain::CollectionMemberships => "collection_memberships",
        SyncDomain::Chats => "chats",
        SyncDomain::ChatMessages => "chat_messages",
    }
}

fn load_dirty_rows_in_tx(tx: &Transaction<'_>) -> AppResult<Vec<RawDirtyRow>> {
    let mut stmt = tx.prepare(
        "SELECT domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                base_supersedes_json, unpublished_review_delta
         FROM sync_dirty_revisions
         ORDER BY counter ASC, revision_seq ASC, domain ASC, entity_id ASC, secondary_id ASC, field ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (
        domain_raw,
        entity_id,
        secondary_id,
        field,
        writer_raw,
        counter,
        revision_seq,
        base_json,
        review_delta,
    ) in rows
    {
        let domain = parse_domain(&domain_raw)?;
        let writer_id = WriterId::parse(&writer_raw)
            .map_err(|e| AppError::Other(format!("corrupt dirty writer_id: {e}")))?;
        let base_supersedes: VersionVector = serde_json::from_str(&base_json)
            .map_err(|e| AppError::Other(format!("corrupt dirty base_supersedes: {e}")))?;
        out.push(RawDirtyRow {
            domain,
            entity_id,
            secondary_id,
            field,
            writer_id,
            counter: u64::try_from(counter)
                .map_err(|_| AppError::Other("negative dirty counter".into()))?,
            revision_seq: u64::try_from(revision_seq)
                .map_err(|_| AppError::Other("negative dirty revision_seq".into()))?,
            base_supersedes,
            unpublished_review_delta: u64::try_from(review_delta)
                .map_err(|_| AppError::Other("negative dirty review delta".into()))?,
        });
    }
    Ok(out)
}

fn reissue_register_candidate<T: Clone + Eq>(
    reg: &mut FieldRegister<T>,
    old_author: AuthoringPair,
    new_author: AuthoringPair,
    base_supersedes: &VersionVector,
) -> AppResult<bool> {
    let Some(candidate) = reg.candidates.iter_mut().find(|c| c.author == old_author) else {
        return Ok(false);
    };
    candidate.author = new_author;
    candidate.supersedes = base_supersedes.clone();
    reg.normalize()
        .map_err(|e| AppError::Other(format!("reissue normalize failed: {e}")))?;
    Ok(true)
}

fn rewrite_lifecycle_coverage(
    domain: SyncDomain,
    entity_id: &str,
    state: &mut LifecycleState,
    new_writer: WriterId,
    reissued_fields: &BTreeMap<(SyncDomain, String, String), ReissuedFieldInfo>,
    reissued_reviews: &BTreeMap<String, ReissuedReviewInfo>,
) {
    let fields = match state {
        LifecycleState::Alive { suppressed_fields } => suppressed_fields,
        LifecycleState::Deleted { covered_fields } => covered_fields,
    };

    for (field_name, vv) in fields.iter_mut() {
        if domain == SyncDomain::VocabWords && field_name == "reviews" {
            if let Some(info) = reissued_reviews.get(entity_id) {
                let covered_old = vv.get(&info.old_writer);
                if covered_old > info.published_old_count {
                    let covered_moved = (covered_old - info.published_old_count)
                        .min(info.moved_new_count);
                    let mut entries = vv.entries().clone();
                    if info.published_old_count > 0 {
                        entries.insert(info.old_writer, info.published_old_count);
                    } else {
                        entries.remove(&info.old_writer);
                    }
                    if covered_moved > 0 {
                        let slot = entries.entry(new_writer).or_insert(0);
                        if covered_moved > *slot {
                            *slot = covered_moved;
                        }
                    }
                    *vv = VersionVector::from_entries(entries);
                }
            }
            continue;
        }

        if let Some(info) =
            reissued_fields.get(&(domain, entity_id.to_string(), field_name.clone()))
        {
            let covered_old = vv.get(&info.old_writer);
            if covered_old > 0 {
                let published_cap = info.base_supersedes.get(&info.old_writer);
                let mut entries = vv.entries().clone();
                let clamped_old = covered_old.min(published_cap);
                if clamped_old > 0 {
                    entries.insert(info.old_writer, clamped_old);
                } else {
                    entries.remove(&info.old_writer);
                }
                if covered_old >= info.old_counter {
                    let slot = entries.entry(new_writer).or_insert(0);
                    if info.new_counter > *slot {
                        *slot = info.new_counter;
                    }
                }
                *vv = VersionVector::from_entries(entries);
            }
        }
    }

    state.normalize();
}

fn has_staged_revisions_table(tx: &Transaction<'_>) -> AppResult<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_staged_revisions')",
        [],
        |r| r.get(0),
    )?)
}

/// Preserve exact staged-to-rotated revision provenance when a writer rotates
/// while a previously staged generation is still pending remote observation.
#[allow(clippy::too_many_arguments)]
fn record_staged_revision_reissue(
    tx: &Transaction<'_>,
    has_staged_table: bool,
    domain: SyncDomain,
    entity_id: &str,
    secondary_id: &str,
    field: &str,
    old_writer: WriterId,
    old_counter: u64,
    old_rev_seq: u64,
    new_writer: WriterId,
    new_counter: u64,
    new_rev_seq: u64,
) -> AppResult<()> {
    if !has_staged_table {
        return Ok(());
    }
    tx.execute(
        "UPDATE sync_staged_revisions
         SET had_newer_edit_at_rotation = CASE
               WHEN had_newer_edit_at_rotation != 0
                 OR COALESCE(reissued_counter, counter) != ?1
                 OR COALESCE(reissued_revision_seq, revision_seq) != ?2
               THEN 1
               ELSE 0
             END,
             reissued_writer_id = ?3,
             reissued_counter = ?4,
             reissued_revision_seq = ?5
         WHERE domain = ?6 AND entity_id = ?7 AND secondary_id = ?8 AND field = ?9
           AND COALESCE(reissued_writer_id, writer_id) = ?10",
        params![
            old_counter as i64,
            old_rev_seq as i64,
            new_writer.to_string(),
            new_counter as i64,
            new_rev_seq as i64,
            domain_as_str(domain),
            entity_id,
            secondary_id,
            field,
            old_writer.to_string(),
        ],
    )?;
    Ok(())
}

fn rotate_writer_in_tx(
    tx: &Transaction<'_>,
    current: Option<&LocalSyncState>,
    new_writer: WriterId,
    new_token: &str,
    now: i64,
) -> AppResult<LocalSyncState> {
    let has_staged_table = has_staged_revisions_table(tx)?;
    let old_writer = current.map(|s| s.writer_id);
    let mut max_revision_seq = current.map_or(0, |s| s.revision_seq);
    let capture_state = match current {
        Some(s) => s.capture_state,
        None => {
            let has_uncaptured_books: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM books WHERE id NOT IN (SELECT id FROM sync_books))",
                [],
                |r| r.get(0),
            )?;
            if has_uncaptured_books {
                CaptureState::Capturing
            } else {
                CaptureState::Active
            }
        }
    };
    let next_generation = current.map_or(1, |s| s.writer_generation.saturating_add(1));

    let dirty_rows = load_dirty_rows_in_tx(tx)?;
    for row in &dirty_rows {
        if row.revision_seq > max_revision_seq {
            max_revision_seq = row.revision_seq;
        }
    }

    let to_reissue: Vec<RawDirtyRow> = dirty_rows
        .into_iter()
        .filter(|row| old_writer.is_none_or(|w| row.writer_id == w))
        .collect();

    let (lifecycle_rows, non_lifecycle_rows): (Vec<RawDirtyRow>, Vec<RawDirtyRow>) =
        to_reissue.into_iter().partition(|r| r.field == "lifecycle");

    let mut next_counter: u64 = 0;
    let mut next_rev_seq: u64 = max_revision_seq;
    let mut reissued_fields: BTreeMap<(SyncDomain, String, String), ReissuedFieldInfo> =
        BTreeMap::new();
    let mut reissued_reviews: BTreeMap<String, ReissuedReviewInfo> = BTreeMap::new();
    let mut vocab_schedule_counters: BTreeMap<String, u64> = BTreeMap::new();

    // Pass 1: reissue all non-lifecycle dirty field candidates (except vocab
    // reviews, which follow right after so they can attach to any schedule counter).
    let (review_rows, field_rows): (Vec<RawDirtyRow>, Vec<RawDirtyRow>) = non_lifecycle_rows
        .into_iter()
        .partition(|r| r.domain == SyncDomain::VocabWords && r.field == "reviews");

    for row in field_rows {
        let old_author = AuthoringPair::new(row.writer_id, row.counter)
            .map_err(|e| AppError::Other(format!("invalid dirty author: {e}")))?;
        let candidate_counter = next_counter + 1;
        let new_author = AuthoringPair::new(new_writer, candidate_counter)
            .map_err(|e| AppError::Other(format!("author allocation failed: {e}")))?;

        let updated = match row.domain {
            SyncDomain::Books => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_books WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: BookRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_books: {e}")))?;
                    let hit = match row.field.as_str() {
                        "title" => reissue_register_candidate(
                            &mut record.title,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        "author" => reissue_register_candidate(
                            &mut record.author,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        "description" => reissue_register_candidate(
                            &mut record.description,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        "genre" => reissue_register_candidate(
                            &mut record.genre,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        other => {
                            return Err(AppError::Other(format!(
                                "unexpected dirty book field: {other}"
                            )));
                        }
                    };
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize book: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode book: {e}")))?;
                        tx.execute(
                            "UPDATE sync_books SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::ReadingStates => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_reading_states WHERE book_id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: ReadingStateRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_reading_states: {e}")))?;
                    let hit = reissue_register_candidate(
                        &mut record.position,
                        old_author,
                        new_author,
                        &row.base_supersedes,
                    )?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize reading_state: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode reading_state: {e}")))?;
                        tx.execute(
                            "UPDATE sync_reading_states SET record_json = ?1, updated_at = ?2 WHERE book_id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Highlights => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_highlights WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: HighlightRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_highlights: {e}")))?;
                    let hit = match row.field.as_str() {
                        "color" => reissue_register_candidate(
                            &mut record.color,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        "note" => reissue_register_candidate(
                            &mut record.note,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        other => {
                            return Err(AppError::Other(format!(
                                "unexpected dirty highlight field: {other}"
                            )));
                        }
                    };
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize highlight: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode highlight: {e}")))?;
                        tx.execute(
                            "UPDATE sync_highlights SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Bookmarks => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_bookmarks WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: BookmarkRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_bookmarks: {e}")))?;
                    let hit = reissue_register_candidate(
                        &mut record.label,
                        old_author,
                        new_author,
                        &row.base_supersedes,
                    )?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize bookmark: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode bookmark: {e}")))?;
                        tx.execute(
                            "UPDATE sync_bookmarks SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::VocabWords => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_vocab_words WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: VocabWordRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_vocab_words: {e}")))?;
                    let hit = reissue_register_candidate(
                        &mut record.schedule,
                        old_author,
                        new_author,
                        &row.base_supersedes,
                    )?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize vocab: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode vocab: {e}")))?;
                        tx.execute(
                            "UPDATE sync_vocab_words SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                        vocab_schedule_counters.insert(row.entity_id.clone(), candidate_counter);
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Collections => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_collections WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: CollectionRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_collections: {e}")))?;
                    let hit = match row.field.as_str() {
                        "name" => reissue_register_candidate(
                            &mut record.name,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        "sort_order" => reissue_register_candidate(
                            &mut record.sort_order,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        other => {
                            return Err(AppError::Other(format!(
                                "unexpected dirty collection field: {other}"
                            )));
                        }
                    };
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize collection: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode collection: {e}")))?;
                        tx.execute(
                            "UPDATE sync_collections SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::CollectionMemberships => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_collection_memberships
                         WHERE collection_id = ?1 AND book_id = ?2",
                        params![row.entity_id, row.secondary_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: CollectionMembershipRecord = serde_json::from_str(&json)
                        .map_err(|e| {
                            AppError::Other(format!("parse sync_collection_memberships: {e}"))
                        })?;
                    let hit = reissue_register_candidate(
                        &mut record.state,
                        old_author,
                        new_author,
                        &row.base_supersedes,
                    )?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize membership: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode membership: {e}")))?;
                        tx.execute(
                            "UPDATE sync_collection_memberships SET record_json = ?1, updated_at = ?2
                             WHERE collection_id = ?3 AND book_id = ?4",
                            params![out, now, row.entity_id, row.secondary_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Chats => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_chats WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: ChatRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_chats: {e}")))?;
                    let hit = match row.field.as_str() {
                        "title" => reissue_register_candidate(
                            &mut record.title,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        "pinned" => reissue_register_candidate(
                            &mut record.pinned,
                            old_author,
                            new_author,
                            &row.base_supersedes,
                        )?,
                        other => {
                            return Err(AppError::Other(format!(
                                "unexpected dirty chat field: {other}"
                            )));
                        }
                    };
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize chat: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode chat: {e}")))?;
                        tx.execute(
                            "UPDATE sync_chats SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::ChatMessages => false,
        };

        if updated {
            next_counter = candidate_counter;
            next_rev_seq += 1;
            tx.execute(
                "UPDATE sync_dirty_revisions
                 SET writer_id = ?1, counter = ?2, revision_seq = ?3, updated_at = ?4
                 WHERE domain = ?5 AND entity_id = ?6 AND secondary_id = ?7 AND field = ?8",
                params![
                    new_writer.to_string(),
                    next_counter as i64,
                    next_rev_seq as i64,
                    now,
                    domain_as_str(row.domain),
                    row.entity_id,
                    row.secondary_id,
                    row.field,
                ],
            )?;
            record_staged_revision_reissue(
                tx,
                has_staged_table,
                row.domain,
                &row.entity_id,
                &row.secondary_id,
                &row.field,
                row.writer_id,
                row.counter,
                row.revision_seq,
                new_writer,
                next_counter,
                next_rev_seq,
            )?;

            let (cov_domain, cov_field) = if row.domain == SyncDomain::ReadingStates {
                (SyncDomain::Books, "reading_state".to_string())
            } else {
                (row.domain, row.field)
            };
            reissued_fields.insert(
                (cov_domain, row.entity_id, cov_field),
                ReissuedFieldInfo {
                    old_writer: row.writer_id,
                    old_counter: row.counter,
                    new_counter: next_counter,
                    base_supersedes: row.base_supersedes,
                },
            );
        }
    }

    // Pass 1b: migrate unpublished vocab review increments onto `new_writer`.
    for row in review_rows {
        if let Some(json) = tx
            .query_row(
                "SELECT record_json FROM sync_vocab_words WHERE id = ?1",
                params![row.entity_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let mut record: VocabWordRecord = serde_json::from_str(&json)
                .map_err(|e| AppError::Other(format!("parse sync_vocab_words: {e}")))?;
            let current_old = record
                .reviews
                .writer_increments
                .get(&row.writer_id)
                .copied()
                .unwrap_or(0);
            let moved = row.unpublished_review_delta.min(current_old);
            let remaining = current_old - moved;
            if remaining == 0 {
                record.reviews.writer_increments.remove(&row.writer_id);
            } else {
                record
                    .reviews
                    .writer_increments
                    .insert(row.writer_id, remaining);
            }
            if moved > 0 {
                let slot = record
                    .reviews
                    .writer_increments
                    .entry(new_writer)
                    .or_insert(0);
                *slot = slot
                    .checked_add(moved)
                    .ok_or_else(|| AppError::Other("vocab review counter overflow".into()))?;
            }
            record
                .normalize()
                .map_err(|e| AppError::Other(format!("normalize vocab reviews: {e}")))?;
            let out = serde_json::to_string(&record)
                .map_err(|e| AppError::Other(format!("encode vocab reviews: {e}")))?;
            tx.execute(
                "UPDATE sync_vocab_words SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![out, now, row.entity_id],
            )?;

            next_rev_seq += 1;
            let attached_counter = vocab_schedule_counters
                .get(&row.entity_id)
                .copied()
                .unwrap_or(0);
            tx.execute(
                "UPDATE sync_dirty_revisions
                 SET writer_id = ?1, counter = ?2, revision_seq = ?3, unpublished_review_delta = ?4, updated_at = ?5
                 WHERE domain = 'vocab_words' AND entity_id = ?6 AND secondary_id = '' AND field = 'reviews'",
                params![
                    new_writer.to_string(),
                    attached_counter as i64,
                    next_rev_seq as i64,
                    moved as i64,
                    now,
                    row.entity_id,
                ],
            )?;
            record_staged_revision_reissue(
                tx,
                has_staged_table,
                SyncDomain::VocabWords,
                &row.entity_id,
                "",
                "reviews",
                row.writer_id,
                row.counter,
                row.revision_seq,
                new_writer,
                attached_counter,
                next_rev_seq,
            )?;

            reissued_reviews.insert(
                row.entity_id,
                ReissuedReviewInfo {
                    old_writer: row.writer_id,
                    published_old_count: remaining,
                    moved_new_count: moved,
                },
            );
        }
    }

    // Pass 2: reissue lifecycle candidates and rewrite any carried field
    // coverage referencing unpublished edits reissued in Pass 1.
    for row in lifecycle_rows {
        let old_author = AuthoringPair::new(row.writer_id, row.counter)
            .map_err(|e| AppError::Other(format!("invalid dirty lifecycle author: {e}")))?;
        let candidate_counter = next_counter + 1;
        let new_author = AuthoringPair::new(new_writer, candidate_counter)
            .map_err(|e| AppError::Other(format!("lifecycle author allocation failed: {e}")))?;

        let rewrite_and_reissue = |lifecycle: &mut FieldRegister<LifecycleState>| -> AppResult<bool> {
            let Some(cand) = lifecycle
                .candidates
                .iter_mut()
                .find(|c| c.author == old_author)
            else {
                return Ok(false);
            };
            rewrite_lifecycle_coverage(
                row.domain,
                &row.entity_id,
                &mut cand.value,
                new_writer,
                &reissued_fields,
                &reissued_reviews,
            );
            cand.author = new_author;
            cand.supersedes = row.base_supersedes.clone();
            lifecycle
                .normalize()
                .map_err(|e| AppError::Other(format!("normalize lifecycle: {e}")))?;
            Ok(true)
        };

        let updated = match row.domain {
            SyncDomain::Books => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_books WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: BookRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_books: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize book: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode book: {e}")))?;
                        tx.execute(
                            "UPDATE sync_books SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Highlights => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_highlights WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: HighlightRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_highlights: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize highlight: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode highlight: {e}")))?;
                        tx.execute(
                            "UPDATE sync_highlights SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Bookmarks => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_bookmarks WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: BookmarkRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_bookmarks: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize bookmark: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode bookmark: {e}")))?;
                        tx.execute(
                            "UPDATE sync_bookmarks SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::VocabWords => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_vocab_words WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: VocabWordRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_vocab_words: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize vocab: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode vocab: {e}")))?;
                        tx.execute(
                            "UPDATE sync_vocab_words SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Collections => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_collections WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: CollectionRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_collections: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize collection: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode collection: {e}")))?;
                        tx.execute(
                            "UPDATE sync_collections SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::Chats => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_chats WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: ChatRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_chats: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize chat: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode chat: {e}")))?;
                        tx.execute(
                            "UPDATE sync_chats SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::ChatMessages => {
                if let Some(json) = tx
                    .query_row(
                        "SELECT record_json FROM sync_chat_messages WHERE id = ?1",
                        params![row.entity_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let mut record: ChatMessageRecord = serde_json::from_str(&json)
                        .map_err(|e| AppError::Other(format!("parse sync_chat_messages: {e}")))?;
                    let hit = rewrite_and_reissue(&mut record.lifecycle)?;
                    if hit {
                        record
                            .normalize()
                            .map_err(|e| AppError::Other(format!("normalize chat_message: {e}")))?;
                        let out = serde_json::to_string(&record)
                            .map_err(|e| AppError::Other(format!("encode chat_message: {e}")))?;
                        tx.execute(
                            "UPDATE sync_chat_messages SET record_json = ?1, updated_at = ?2 WHERE id = ?3",
                            params![out, now, row.entity_id],
                        )?;
                    }
                    hit
                } else {
                    false
                }
            }
            SyncDomain::ReadingStates | SyncDomain::CollectionMemberships => false,
        };

        if updated {
            next_counter = candidate_counter;
            next_rev_seq += 1;
            tx.execute(
                "UPDATE sync_dirty_revisions
                 SET writer_id = ?1, counter = ?2, revision_seq = ?3, updated_at = ?4
                 WHERE domain = ?5 AND entity_id = ?6 AND secondary_id = ?7 AND field = ?8",
                params![
                    new_writer.to_string(),
                    next_counter as i64,
                    next_rev_seq as i64,
                    now,
                    domain_as_str(row.domain),
                    row.entity_id,
                    row.secondary_id,
                    row.field,
                ],
            )?;
            record_staged_revision_reissue(
                tx,
                has_staged_table,
                row.domain,
                &row.entity_id,
                &row.secondary_id,
                &row.field,
                row.writer_id,
                row.counter,
                row.revision_seq,
                new_writer,
                next_counter,
                next_rev_seq,
            )?;
        }
    }

    tx.execute(
        "INSERT INTO sync_local_state
           (id, writer_id, counter, revision_seq, install_token, capture_state, writer_generation, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
           writer_id = excluded.writer_id,
           counter = excluded.counter,
           revision_seq = excluded.revision_seq,
           install_token = excluded.install_token,
           capture_state = excluded.capture_state,
           writer_generation = excluded.writer_generation,
           updated_at = excluded.updated_at",
        params![
            new_writer.to_string(),
            next_counter as i64,
            next_rev_seq as i64,
            new_token,
            capture_state.as_str(),
            next_generation as i64,
            now,
        ],
    )?;

    Ok(LocalSyncState {
        writer_id: new_writer,
        counter: next_counter,
        revision_seq: next_rev_seq,
        install_token: new_token.to_string(),
        capture_state,
        writer_generation: next_generation,
        updated_at: now,
    })
}
