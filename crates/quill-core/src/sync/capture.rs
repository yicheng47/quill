//! Incremental local sync history capture in SQLite (#370 M3a).
//!
//! Routes every synced library mutation through the same `BEGIN IMMEDIATE`
//! transaction as the user edit and monotonic counter allocation, keeping
//! storage incremental per entity (a page turn touches only one reading-state
//! row and one coalesced dirty-revision row) and reusing `sync::merge` records
//! directly.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::sync::blob::{book_media_type, content_ref_from_file, cover_ref_from_bytes};
use crate::sync::identity::{
    ensure_or_rotate_identity, ensure_sync_schema_ready_on, load_local_state_opt_on,
    prepare_write_guard, CaptureState, LocalSyncState,
};
use crate::sync::merge::{
    author_keep, AuthoringPair, BookFormat, BookRecord, BookmarkRecord, ChatMessageRecord,
    ChatRecord, CollectionMembershipRecord, CollectionRecord, ContentRef, FieldCandidate,
    FieldRegister, HighlightRecord, LifecycleState, MembershipState, MergeError, ReadingPosition,
    ReadingStateRecord, ReadingStatus, ReplicaState, ReviewCounter, SyncDomain, VersionVector,
    VocabMastery, VocabSchedule, VocabWordRecord, WriterId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturedParentStatus {
    Alive,
    Deleted,
    NotSeeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyRevision {
    pub domain: SyncDomain,
    pub entity_id: String,
    pub secondary_id: String,
    pub field: String,
    pub writer_id: WriterId,
    pub counter: u64,
    pub revision_seq: u64,
    pub base_supersedes: VersionVector,
    pub unpublished_review_delta: u64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct BookCreateInput<'a> {
    pub id: &'a str,
    pub format: BookFormat,
    pub file_ref: ContentRef,
    pub cover_ref: Option<ContentRef>,
    pub created_at: i64,
    pub title: &'a str,
    pub author: &'a str,
    pub description: Option<&'a str>,
    pub genre: Option<&'a str>,
    pub initial_position: ReadingPosition,
}

pub fn parse_book_format(raw: &str) -> BookFormat {
    if raw.eq_ignore_ascii_case("pdf") {
        BookFormat::Pdf
    } else {
        BookFormat::Epub
    }
}

pub fn parse_reading_status(raw: &str) -> AppResult<ReadingStatus> {
    match raw {
        "unread" => Ok(ReadingStatus::Unread),
        "reading" => Ok(ReadingStatus::Reading),
        "finished" => Ok(ReadingStatus::Finished),
        other => Err(AppError::Other(format!("invalid reading status: {other}"))),
    }
}

pub fn parse_vocab_mastery(raw: &str) -> AppResult<VocabMastery> {
    match raw {
        "new" => Ok(VocabMastery::New),
        "learning" => Ok(VocabMastery::Learning),
        "mastered" => Ok(VocabMastery::Mastered),
        other => Err(AppError::Other(format!("invalid vocab mastery: {other}"))),
    }
}

/// Normalize a persisted SQLite `(status, progress, current_cfi)` triple into a
/// valid M2a `ReadingPosition`. Legacy pre-370 rows that were marked `finished`
/// with `progress < 100` normalize to `100` so capture never fails validation.
pub fn normalize_reading_position(
    status_raw: &str,
    progress: i32,
    locator: Option<String>,
) -> AppResult<ReadingPosition> {
    let status = parse_reading_status(status_raw)?;
    let progress_u8 = if status == ReadingStatus::Finished {
        100
    } else {
        progress.clamp(0, 100) as u8
    };
    ReadingPosition::new(status, progress_u8, locator)
        .map_err(|e| AppError::Other(format!("invalid reading position: {e}")))
}

pub(crate) fn domain_as_str(domain: SyncDomain) -> &'static str {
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

pub(crate) fn parse_domain(raw: &str) -> AppResult<SyncDomain> {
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

pub(crate) fn carried_coverage(lifecycle: &FieldRegister<LifecycleState>) -> BTreeMap<String, VersionVector> {
    let mut union: BTreeMap<String, VersionVector> = BTreeMap::new();
    for candidate in lifecycle.candidates() {
        for (field, vv) in candidate.value.carried_fields() {
            union.entry(field.clone()).or_default().merge_from(vv);
        }
    }
    for vv in union.values_mut() {
        vv.normalize();
    }
    union.retain(|_, vv| !vv.is_empty());
    union
}

/// Compute the published causal base to store on `sync_dirty_revisions` when
/// `writer` authors a new candidate with `new_supersedes` on a field that may
/// already have an unpublished dirty candidate.
fn compute_next_base_supersedes(
    new_supersedes: &VersionVector,
    writer: WriterId,
    existing_dirty: Option<(WriterId, u64, &VersionVector)>,
) -> VersionVector {
    let mut base = new_supersedes.clone();
    if let Some((dirty_writer, dirty_counter, prev_base)) = existing_dirty {
        if dirty_writer == writer && base.get(&writer) >= dirty_counter {
            let mut entries = base.entries().clone();
            let prev_writer_base = prev_base.get(&writer);
            if prev_writer_base > 0 {
                entries.insert(writer, prev_writer_base);
            } else {
                entries.remove(&writer);
            }
            base = VersionVector::from_entries(entries);
            base.merge_from(prev_base);
        }
    }
    base.normalize();
    base
}

fn to_app_err<E: std::fmt::Display>(context: &str, err: E) -> AppError {
    AppError::Other(format!("{context}: {err}"))
}

/// Active transaction-scoped capture context holding the replica's current
/// writer identity, counter, and revision sequence. Flushed back to
/// `sync_local_state` only when an edit actually allocates a counter/revision.
pub struct SyncTxContext {
    state: LocalSyncState,
    now: i64,
    state_dirty: bool,
}

impl SyncTxContext {
    fn new(state: LocalSyncState, now: i64) -> Self {
        Self {
            state,
            now,
            state_dirty: false,
        }
    }

    pub fn capture_state(&self) -> CaptureState {
        self.state.capture_state
    }

    pub fn is_recording(&self) -> bool {
        self.state.capture_state.is_recording()
    }

    pub fn writer_id(&self) -> WriterId {
        self.state.writer_id
    }

    #[cfg(test)]
    pub(crate) fn counter(&self) -> u64 {
        self.state.counter
    }

    pub(crate) fn peek_next_author(&self) -> AppResult<AuthoringPair> {
        let next = self
            .state
            .counter
            .checked_add(1)
            .ok_or_else(|| AppError::Other("sync counter overflow".into()))?;
        AuthoringPair::new(self.state.writer_id, next).map_err(|e| to_app_err("alloc author", e))
    }

    pub(crate) fn alloc_author(&mut self) -> AppResult<AuthoringPair> {
        let author = self.peek_next_author()?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        Ok(author)
    }

    pub(crate) fn commit_peeked_author(&mut self, author: AuthoringPair) {
        self.state.counter = author.counter;
        self.state_dirty = true;
    }

    pub(crate) fn now(&self) -> i64 {
        self.now
    }

    fn alloc_revision_seq(&mut self) -> AppResult<u64> {
        let next = self
            .state
            .revision_seq
            .checked_add(1)
            .ok_or_else(|| AppError::Other("sync revision_seq overflow".into()))?;
        self.state.revision_seq = next;
        self.state_dirty = true;
        Ok(next)
    }

    fn flush(&mut self, tx: &Transaction<'_>) -> AppResult<()> {
        if !self.state_dirty {
            return Ok(());
        }
        tx.execute(
            "UPDATE sync_local_state
             SET counter = ?1, revision_seq = ?2, capture_state = ?3, updated_at = ?4
             WHERE id = 1",
            params![
                self.state.counter as i64,
                self.state.revision_seq as i64,
                self.state.capture_state.as_str(),
                self.now,
            ],
        )?;
        self.state_dirty = false;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_dirty_field(
        &mut self,
        tx: &Transaction<'_>,
        domain: SyncDomain,
        entity_id: &str,
        secondary_id: &str,
        field: &str,
        author: AuthoringPair,
        new_supersedes: &VersionVector,
    ) -> AppResult<()> {
        let domain_str = domain_as_str(domain);
        let existing: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT writer_id, counter, base_supersedes_json
                 FROM sync_dirty_revisions
                 WHERE domain = ?1 AND entity_id = ?2 AND secondary_id = ?3 AND field = ?4",
                params![domain_str, entity_id, secondary_id, field],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let parsed_existing = match existing {
            Some((w_raw, c, base_json)) => {
                let w = WriterId::parse(&w_raw).map_err(|e| to_app_err("dirty writer", e))?;
                let c_u64 = u64::try_from(c)
                    .map_err(|_| AppError::Other("negative dirty counter".into()))?;
                let base_vv: VersionVector = serde_json::from_str(&base_json)
                    .map_err(|e| to_app_err("dirty base_supersedes", e))?;
                Some((w, c_u64, base_vv))
            }
            None => None,
        };

        let next_base = compute_next_base_supersedes(
            new_supersedes,
            author.writer,
            parsed_existing.as_ref().map(|(w, c, b)| (*w, *c, b)),
        );
        let base_json = serde_json::to_string(&next_base)
            .map_err(|e| to_app_err("encode base_supersedes", e))?;
        let rev_seq = self.alloc_revision_seq()?;

        tx.execute(
            "INSERT INTO sync_dirty_revisions
               (domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                base_supersedes_json, unpublished_review_delta, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)
             ON CONFLICT(domain, entity_id, secondary_id, field) DO UPDATE SET
               writer_id = excluded.writer_id,
               counter = excluded.counter,
               revision_seq = excluded.revision_seq,
               base_supersedes_json = excluded.base_supersedes_json,
               updated_at = excluded.updated_at",
            params![
                domain_str,
                entity_id,
                secondary_id,
                field,
                author.writer.to_string(),
                author.counter as i64,
                rev_seq as i64,
                base_json,
                self.now,
            ],
        )?;
        Ok(())
    }

    fn record_dirty_review(
        &mut self,
        tx: &Transaction<'_>,
        vocab_id: &str,
        author: AuthoringPair,
    ) -> AppResult<()> {
        let existing_delta: i64 = tx
            .query_row(
                "SELECT unpublished_review_delta
                 FROM sync_dirty_revisions
                 WHERE domain = 'vocab_words' AND entity_id = ?1 AND secondary_id = '' AND field = 'reviews'",
                params![vocab_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let next_delta = existing_delta
            .checked_add(1)
            .ok_or_else(|| AppError::Other("vocab review delta overflow".into()))?;
        let rev_seq = self.alloc_revision_seq()?;

        tx.execute(
            "INSERT INTO sync_dirty_revisions
               (domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                base_supersedes_json, unpublished_review_delta, updated_at)
             VALUES ('vocab_words', ?1, '', 'reviews', ?2, ?3, ?4, '{}', ?5, ?6)
             ON CONFLICT(domain, entity_id, secondary_id, field) DO UPDATE SET
               writer_id = excluded.writer_id,
               counter = excluded.counter,
               revision_seq = excluded.revision_seq,
               unpublished_review_delta = excluded.unpublished_review_delta,
               updated_at = excluded.updated_at",
            params![
                vocab_id,
                author.writer.to_string(),
                author.counter as i64,
                rev_seq as i64,
                next_delta,
                self.now,
            ],
        )?;
        Ok(())
    }

    fn book_has_alive_descendant(tx: &Transaction<'_>, book_id: &str) -> AppResult<bool> {
        for (sql, kind) in [
            (
                "SELECT record_json FROM sync_highlights WHERE book_id = ?1",
                "hl",
            ),
            (
                "SELECT record_json FROM sync_bookmarks WHERE book_id = ?1",
                "bm",
            ),
            (
                "SELECT record_json FROM sync_vocab_words WHERE book_id = ?1",
                "vw",
            ),
            (
                "SELECT record_json FROM sync_chats WHERE book_id = ?1",
                "chat",
            ),
            (
                "SELECT record_json FROM sync_collection_memberships WHERE book_id = ?1",
                "mem",
            ),
        ] {
            let mut stmt = tx.prepare(sql)?;
            let raws = stmt
                .query_map(params![book_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for raw in raws {
                let alive = match kind {
                    "hl" => serde_json::from_str::<HighlightRecord>(&raw)
                        .map_err(|e| to_app_err("parse sync_highlights", e))?
                        .evaluate_intrinsic()
                        .is_intrinsically_alive(),
                    "bm" => serde_json::from_str::<BookmarkRecord>(&raw)
                        .map_err(|e| to_app_err("parse sync_bookmarks", e))?
                        .evaluate_intrinsic()
                        .is_intrinsically_alive(),
                    "vw" => serde_json::from_str::<VocabWordRecord>(&raw)
                        .map_err(|e| to_app_err("parse sync_vocab_words", e))?
                        .evaluate_intrinsic()
                        .is_intrinsically_alive(),
                    "chat" => {
                        let chat = serde_json::from_str::<ChatRecord>(&raw)
                            .map_err(|e| to_app_err("parse sync_chats", e))?;
                        chat.evaluate_intrinsic().is_intrinsically_alive()
                            || Self::chat_has_alive_message(tx, &chat.id)?
                    }
                    "mem" => serde_json::from_str::<CollectionMembershipRecord>(&raw)
                        .map_err(|e| to_app_err("parse sync_collection_memberships", e))?
                        .is_present(),
                    _ => false,
                };
                if alive {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn chat_has_alive_message(tx: &Transaction<'_>, chat_id: &str) -> AppResult<bool> {
        let mut stmt = tx.prepare("SELECT record_json FROM sync_chat_messages WHERE chat_id = ?1")?;
        let raws = stmt
            .query_map(params![chat_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for raw in raws {
            let msg: ChatMessageRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_chat_messages", e))?;
            if msg.evaluate_intrinsic().is_intrinsically_alive() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn book_capture_status(tx: &Transaction<'_>, book_id: &str) -> AppResult<CapturedParentStatus> {
        let Some((is_deleted, raw)): Option<(i64, String)> = tx
            .query_row(
                "SELECT is_deleted, record_json FROM sync_books WHERE id = ?1",
                params![book_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        else {
            return Ok(CapturedParentStatus::NotSeeded);
        };
        if is_deleted != 0 {
            return Ok(CapturedParentStatus::Deleted);
        }
        let rec: BookRecord =
            serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_books", e))?;
        let reading_state = Self::load_reading_state(tx, book_id)?;
        if rec
            .evaluate_intrinsic(reading_state.as_ref())
            .is_intrinsically_alive()
            || Self::book_has_alive_descendant(tx, book_id)?
        {
            Ok(CapturedParentStatus::Alive)
        } else {
            Ok(CapturedParentStatus::Deleted)
        }
    }

    fn collection_capture_status(
        tx: &Transaction<'_>,
        collection_id: &str,
    ) -> AppResult<CapturedParentStatus> {
        let Some(rec) = Self::load_collection(tx, collection_id)? else {
            return Ok(CapturedParentStatus::NotSeeded);
        };
        if rec.evaluate_intrinsic().is_intrinsically_alive() {
            return Ok(CapturedParentStatus::Alive);
        }
        let mut stmt = tx.prepare(
            "SELECT record_json FROM sync_collection_memberships WHERE collection_id = ?1",
        )?;
        let raws = stmt
            .query_map(params![collection_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for raw in raws {
            let m: CollectionMembershipRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_collection_memberships", e))?;
            if m.is_present() {
                return Ok(CapturedParentStatus::Alive);
            }
        }
        Ok(CapturedParentStatus::Deleted)
    }

    fn chat_capture_status(tx: &Transaction<'_>, chat_id: &str) -> AppResult<Option<(bool, String)>> {
        let Some(rec) = Self::load_chat(tx, chat_id)? else {
            return Ok(None);
        };
        let alive = rec.evaluate_intrinsic().is_intrinsically_alive()
            || Self::chat_has_alive_message(tx, chat_id)?;
        Ok(Some((alive, rec.book_id)))
    }

    fn ensure_book_parent_for_child(&self, tx: &Transaction<'_>, book_id: &str) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        match Self::book_capture_status(tx, book_id)? {
            CapturedParentStatus::Alive => Ok(true),
            CapturedParentStatus::Deleted => Err(AppError::Other(format!(
                "Cannot record child for deleted book: {book_id}"
            ))),
            CapturedParentStatus::NotSeeded => {
                let live_exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
                    params![book_id],
                    |r| r.get(0),
                )?;
                if self.capture_state() == CaptureState::Capturing && live_exists {
                    Ok(false)
                } else {
                    Err(AppError::Other(format!(
                        "Parent book is not captured: {book_id}"
                    )))
                }
            }
        }
    }

    fn ensure_membership_parents(
        &self,
        tx: &Transaction<'_>,
        collection_id: &str,
        book_id: &str,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let col_status = Self::collection_capture_status(tx, collection_id)?;
        let book_status = Self::book_capture_status(tx, book_id)?;
        if matches!(col_status, CapturedParentStatus::Deleted) {
            return Err(AppError::Other(format!(
                "Cannot add membership to deleted collection: {collection_id}"
            )));
        }
        if matches!(book_status, CapturedParentStatus::Deleted) {
            return Err(AppError::Other(format!(
                "Cannot add membership for deleted book: {book_id}"
            )));
        }
        if matches!(col_status, CapturedParentStatus::Alive)
            && matches!(book_status, CapturedParentStatus::Alive)
        {
            return Ok(true);
        }
        let parents_live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM collections WHERE id = ?1)
                AND EXISTS(SELECT 1 FROM books WHERE id = ?2)",
            params![collection_id, book_id],
            |r| r.get(0),
        )?;
        if self.capture_state() == CaptureState::Capturing && parents_live {
            Ok(false)
        } else {
            Err(AppError::Other(format!(
                "Membership parents are not captured: collection={collection_id}, book={book_id}"
            )))
        }
    }

    fn ensure_chat_parent_for_message(
        &self,
        tx: &Transaction<'_>,
        chat_id: &str,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        match Self::chat_capture_status(tx, chat_id)? {
            Some((true, book_id)) => match Self::book_capture_status(tx, &book_id)? {
                CapturedParentStatus::Alive => Ok(true),
                CapturedParentStatus::Deleted => Err(AppError::Other(format!(
                    "Cannot record chat message for deleted book: {book_id}"
                ))),
                CapturedParentStatus::NotSeeded => Err(AppError::Other(format!(
                    "Parent book is not captured for chat {chat_id}: {book_id}"
                ))),
            },
            Some((false, _)) => Err(AppError::Other(format!(
                "Cannot record message for deleted chat: {chat_id}"
            ))),
            None => {
                let live_exists: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1
                        FROM chats c
                        INNER JOIN books b ON b.id = c.book_id
                        WHERE c.id = ?1
                     )",
                    params![chat_id],
                    |r| r.get(0),
                )?;
                if self.capture_state() == CaptureState::Capturing && live_exists {
                    Ok(false)
                } else {
                    Err(AppError::Other(format!(
                        "Parent chat is not captured: {chat_id}"
                    )))
                }
            }
        }
    }

    pub(crate) fn load_book(tx: &Transaction<'_>, book_id: &str) -> AppResult<Option<BookRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_books WHERE id = ?1",
            params![book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_books", e)))
        .transpose()
    }

    pub(crate) fn save_book(&self, tx: &Transaction<'_>, record: &BookRecord, is_deleted: bool) -> AppResult<()> {
        let json = serde_json::to_string(record).map_err(|e| to_app_err("encode sync_books", e))?;
        tx.execute(
            "INSERT INTO sync_books (id, record_json, is_deleted, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               record_json = excluded.record_json,
               is_deleted = excluded.is_deleted,
               updated_at = excluded.updated_at",
            params![record.id, json, i64::from(is_deleted), self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_reading_state(
        tx: &Transaction<'_>,
        book_id: &str,
    ) -> AppResult<Option<ReadingStateRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_reading_states WHERE book_id = ?1",
            params![book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| {
            serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_reading_states", e))
        })
        .transpose()
    }

    pub(crate) fn save_reading_state(&self, tx: &Transaction<'_>, record: &ReadingStateRecord) -> AppResult<()> {
        let json = serde_json::to_string(record)
            .map_err(|e| to_app_err("encode sync_reading_states", e))?;
        tx.execute(
            "INSERT INTO sync_reading_states (book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(book_id) DO UPDATE SET
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.book_id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_highlight(tx: &Transaction<'_>, id: &str) -> AppResult<Option<HighlightRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_highlights WHERE id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_highlights", e)))
        .transpose()
    }

    pub(crate) fn save_highlight(&self, tx: &Transaction<'_>, record: &HighlightRecord) -> AppResult<()> {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_highlights", e))?;
        tx.execute(
            "INSERT INTO sync_highlights (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_bookmark(tx: &Transaction<'_>, id: &str) -> AppResult<Option<BookmarkRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_bookmarks WHERE id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_bookmarks", e)))
        .transpose()
    }

    pub(crate) fn save_bookmark(&self, tx: &Transaction<'_>, record: &BookmarkRecord) -> AppResult<()> {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_bookmarks", e))?;
        tx.execute(
            "INSERT INTO sync_bookmarks (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_vocab(tx: &Transaction<'_>, id: &str) -> AppResult<Option<VocabWordRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_vocab_words WHERE id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_vocab_words", e)))
        .transpose()
    }

    pub(crate) fn save_vocab(&self, tx: &Transaction<'_>, record: &VocabWordRecord) -> AppResult<()> {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_vocab_words", e))?;
        tx.execute(
            "INSERT INTO sync_vocab_words (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_collection(tx: &Transaction<'_>, id: &str) -> AppResult<Option<CollectionRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_collections WHERE id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_collections", e)))
        .transpose()
    }

    pub(crate) fn save_collection(&self, tx: &Transaction<'_>, record: &CollectionRecord) -> AppResult<()> {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_collections", e))?;
        tx.execute(
            "INSERT INTO sync_collections (id, record_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_membership(
        tx: &Transaction<'_>,
        collection_id: &str,
        book_id: &str,
    ) -> AppResult<Option<CollectionMembershipRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_collection_memberships
             WHERE collection_id = ?1 AND book_id = ?2",
            params![collection_id, book_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| {
            serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_collection_memberships", e))
        })
        .transpose()
    }

    pub(crate) fn save_membership(
        &self,
        tx: &Transaction<'_>,
        record: &CollectionMembershipRecord,
    ) -> AppResult<()> {
        let json = serde_json::to_string(record)
            .map_err(|e| to_app_err("encode sync_collection_memberships", e))?;
        tx.execute(
            "INSERT INTO sync_collection_memberships (collection_id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(collection_id, book_id) DO UPDATE SET
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.collection_id, record.book_id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn load_chat(tx: &Transaction<'_>, id: &str) -> AppResult<Option<ChatRecord>> {
        tx.query_row(
            "SELECT record_json FROM sync_chats WHERE id = ?1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_chats", e)))
        .transpose()
    }

    pub(crate) fn save_chat(&self, tx: &Transaction<'_>, record: &ChatRecord) -> AppResult<()> {
        let json = serde_json::to_string(record).map_err(|e| to_app_err("encode sync_chats", e))?;
        tx.execute(
            "INSERT INTO sync_chats (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, self.now],
        )?;
        Ok(())
    }

    pub(crate) fn save_chat_message(&self, tx: &Transaction<'_>, record: &ChatMessageRecord) -> AppResult<()> {
        let msg_order = i64::try_from(record.order)
            .map_err(|_| AppError::Other(MergeError::InvalidMessageOrder(0).to_string()))?;
        let json = serde_json::to_string(record)
            .map_err(|e| to_app_err("encode sync_chat_messages", e))?;
        tx.execute(
            "INSERT INTO sync_chat_messages (id, chat_id, msg_order, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               chat_id = excluded.chat_id,
               msg_order = excluded.msg_order,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.chat_id, msg_order, json, self.now],
        )?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Books & Reading state
    // -------------------------------------------------------------------------

    pub fn record_book_created(
        &mut self,
        tx: &Transaction<'_>,
        input: BookCreateInput<'_>,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        input
            .file_ref
            .validate()
            .map_err(|e| to_app_err("book file_ref", e))?;
        if let Some(cover) = &input.cover_ref {
            cover.validate().map_err(|e| to_app_err("book cover_ref", e))?;
        }
        input
            .initial_position
            .validate()
            .map_err(|e| to_app_err("book initial_position", e))?;

        let lifecycle_author = self.alloc_author()?;
        let title_author = self.alloc_author()?;
        let author_field_author = self.alloc_author()?;

        let empty = VersionVector::new();
        let mut record = BookRecord {
            id: input.id.to_string(),
            format: input.format,
            file_ref: input.file_ref,
            cover_ref: input.cover_ref,
            created_at: input.created_at,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("book lifecycle", e))?,
            )
            .map_err(|e| to_app_err("book lifecycle register", e))?,
            title: FieldRegister::from_candidate(
                FieldCandidate::new(input.title.to_string(), title_author, empty.clone())
                    .map_err(|e| to_app_err("book title", e))?,
            )
            .map_err(|e| to_app_err("book title register", e))?,
            author: FieldRegister::from_candidate(
                FieldCandidate::new(input.author.to_string(), author_field_author, empty.clone())
                    .map_err(|e| to_app_err("book author", e))?,
            )
            .map_err(|e| to_app_err("book author register", e))?,
            description: FieldRegister::new(),
            genre: FieldRegister::new(),
        };

        let desc_author = if let Some(desc) = input.description {
            let a = self.alloc_author()?;
            record.description = FieldRegister::from_candidate(
                FieldCandidate::new(Some(desc.to_string()), a, empty.clone())
                    .map_err(|e| to_app_err("book description", e))?,
            )
            .map_err(|e| to_app_err("book description register", e))?;
            Some(a)
        } else {
            None
        };

        let genre_author = if let Some(g) = input.genre {
            let a = self.alloc_author()?;
            record.genre = FieldRegister::from_candidate(
                FieldCandidate::new(Some(g.to_string()), a, empty.clone())
                    .map_err(|e| to_app_err("book genre", e))?,
            )
            .map_err(|e| to_app_err("book genre register", e))?;
            Some(a)
        } else {
            None
        };

        self.save_book(tx, &record, false)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            input.id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            input.id,
            "",
            "title",
            title_author,
            &empty,
        )?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            input.id,
            "",
            "author",
            author_field_author,
            &empty,
        )?;
        if let Some(a) = desc_author {
            self.record_dirty_field(tx, SyncDomain::Books, input.id, "", "description", a, &empty)?;
        }
        if let Some(a) = genre_author {
            self.record_dirty_field(tx, SyncDomain::Books, input.id, "", "genre", a, &empty)?;
        }

        let pos_author = self.alloc_author()?;
        let rs = ReadingStateRecord::new(
            input.id,
            FieldRegister::from_candidate(
                FieldCandidate::new(input.initial_position, pos_author, empty.clone())
                    .map_err(|e| to_app_err("reading_state candidate", e))?,
            )
            .map_err(|e| to_app_err("reading_state register", e))?,
        )
        .map_err(|e| to_app_err("reading_state record", e))?;
        self.save_reading_state(tx, &rs)?;
        self.record_dirty_field(
            tx,
            SyncDomain::ReadingStates,
            input.id,
            "",
            "position",
            pos_author,
            &empty,
        )?;
        Ok(true)
    }

    pub fn record_book_title(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        title: String,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_book(tx, book_id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .title
            .effective_register(covered.get("title"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == title {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .title
            .author_superseding_all(author, title)
            .map_err(|e| to_app_err("record_book_title", e))?;
        self.save_book(tx, &record, false)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            book_id,
            "",
            "title",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_book_author(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        book_author: String,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_book(tx, book_id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .author
            .effective_register(covered.get("author"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == book_author {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .author
            .author_superseding_all(author, book_author)
            .map_err(|e| to_app_err("record_book_author", e))?;
        self.save_book(tx, &record, false)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            book_id,
            "",
            "author",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_book_genre(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        genre: Option<String>,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_book(tx, book_id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .genre
            .effective_register(covered.get("genre"))
            .grouped_values();
        let unchanged = match groups.len() {
            0 => genre.is_none(),
            1 => groups[0].value == genre,
            _ => false,
        };
        if unchanged {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .genre
            .author_superseding_all(author, genre)
            .map_err(|e| to_app_err("record_book_genre", e))?;
        self.save_book(tx, &record, false)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            book_id,
            "",
            "genre",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_reading_position(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        position: ReadingPosition,
    ) -> AppResult<bool> {
        Ok(self
            .record_reading_position_returning_candidate(tx, book_id, position)?
            .is_some())
    }

    pub(crate) fn record_reading_position_returning_candidate(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        position: ReadingPosition,
    ) -> AppResult<Option<FieldCandidate<ReadingPosition>>> {
        if !self.is_recording() {
            return Ok(None);
        }
        position
            .validate()
            .map_err(|e| to_app_err("reading position", e))?;
        let Some(book) = Self::load_book(tx, book_id)? else {
            return Ok(None);
        };
        let covered = carried_coverage(&book.lifecycle).remove("reading_state");

        let mut rs = match Self::load_reading_state(tx, book_id)? {
            Some(existing) => existing,
            None => ReadingStateRecord::new(book_id, FieldRegister::new())
                .map_err(|e| to_app_err("reading_state init", e))?,
        };
        let groups = rs
            .position
            .effective_register(covered.as_ref())
            .grouped_values();
        match groups.len() {
            1 if groups[0].value == position => return Ok(None),
            n if n > 1 => {
                return Err(AppError::Other(format!(
                    "unresolved conflict on reading_state for {book_id}"
                )));
            }
            _ => {}
        }

        let author = self.alloc_author()?;
        let cand = rs
            .position
            .author_superseding_all(author, position)
            .map_err(|e| to_app_err("record_reading_position", e))?;
        self.save_reading_state(tx, &rs)?;
        self.record_dirty_field(
            tx,
            SyncDomain::ReadingStates,
            book_id,
            "",
            "position",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(Some(cand))
    }

    /// Record a genuine page turn from an open reading session using ONLY the
    /// session's causal basis (plus any surviving same-writer candidate to
    /// uphold M2 per-writer causal linearity), never superseding unseen remote
    /// positions and never rejecting genuine turns during conflicts.
    pub(crate) fn record_reading_position_from_session(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        position: ReadingPosition,
        basis: &[FieldCandidate<ReadingPosition>],
    ) -> AppResult<Option<(FieldCandidate<ReadingPosition>, crate::sync::merge::ReadingStateProjection)>>
    {
        if !self.is_recording() {
            return Ok(None);
        }
        position
            .validate()
            .map_err(|e| to_app_err("reading position", e))?;
        let Some(book) = Self::load_book(tx, book_id)? else {
            return Ok(None);
        };
        let covered = carried_coverage(&book.lifecycle).remove("reading_state");

        let mut rs = match Self::load_reading_state(tx, book_id)? {
            Some(existing) => existing,
            None => ReadingStateRecord::new(book_id, FieldRegister::new())
                .map_err(|e| to_app_err("reading_state init", e))?,
        };

        let mut used: Vec<FieldCandidate<ReadingPosition>> = basis.to_vec();
        let writer = self.writer_id();
        let mut current_supersedes = {
            let refs: Vec<&FieldCandidate<ReadingPosition>> = used.iter().collect();
            FieldRegister::supersedes_from(&refs)
        };
        for existing in rs.position.candidates() {
            if existing.author.writer == writer
                && !current_supersedes.contains(&existing.author)
                && !used.iter().any(|c| c.author == existing.author)
            {
                used.push(existing.clone());
                current_supersedes.merge_from(&existing.supersedes);
                current_supersedes.insert(existing.author);
            }
        }

        let author = self.peek_next_author()?;
        let cand = rs
            .position
            .author_from_candidates(author, position, &used)
            .map_err(|e| to_app_err("record_reading_position_from_session", e))?;
        self.commit_peeked_author(author);
        self.save_reading_state(tx, &rs)?;
        self.record_dirty_field(
            tx,
            SyncDomain::ReadingStates,
            book_id,
            "",
            "position",
            cand.author,
            &cand.supersedes,
        )?;
        let projection = rs.project_with_coverage(covered.as_ref());
        Ok(Some((cand, projection)))
    }

    /// Capture an explicit book deletion and its full M2b descendant cascade
    /// BEFORE live rows are removed. Preserves full records and `covered_fields`
    /// so concurrent edits on peers survive deletion cleanly.
    pub fn record_book_deleted(&mut self, tx: &Transaction<'_>, book_id: &str) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut book) = Self::load_book(tx, book_id)? else {
            return Ok(false);
        };
        let reading_state = Self::load_reading_state(tx, book_id)?;

        // Load all descendants for this book in deterministic ascending ID order.
        let mut highlights: Vec<HighlightRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_highlights WHERE book_id = ?1 ORDER BY id ASC",
            )?;
            let raws = stmt
                .query_map(params![book_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse hl", e)))
                .collect::<AppResult<Vec<_>>>()?
        };

        let mut bookmarks: Vec<BookmarkRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_bookmarks WHERE book_id = ?1 ORDER BY id ASC",
            )?;
            let raws = stmt
                .query_map(params![book_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse bm", e)))
                .collect::<AppResult<Vec<_>>>()?
        };

        let mut vocab_words: Vec<VocabWordRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_vocab_words WHERE book_id = ?1 ORDER BY id ASC",
            )?;
            let raws = stmt
                .query_map(params![book_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse vw", e)))
                .collect::<AppResult<Vec<_>>>()?
        };

        let mut chats: Vec<ChatRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_chats WHERE book_id = ?1 ORDER BY id ASC",
            )?;
            let raws = stmt
                .query_map(params![book_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse chat", e)))
                .collect::<AppResult<Vec<_>>>()?
        };

        let mut chat_messages_by_chat: BTreeMap<String, Vec<ChatMessageRecord>> = BTreeMap::new();
        for chat in &chats {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_chat_messages WHERE chat_id = ?1 ORDER BY id ASC",
            )?;
            let raws = stmt
                .query_map(params![chat.id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let msgs = raws
                .into_iter()
                .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse msg", e)))
                .collect::<AppResult<Vec<ChatMessageRecord>>>()?;
            chat_messages_by_chat.insert(chat.id.clone(), msgs);
        }

        let mut memberships: Vec<CollectionMembershipRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_collection_memberships
                 WHERE book_id = ?1 ORDER BY collection_id ASC",
            )?;
            let raws = stmt
                .query_map(params![book_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| {
                    serde_json::from_str(&raw).map_err(|e| to_app_err("parse membership", e))
                })
                .collect::<AppResult<Vec<_>>>()?
        };

        // Determine bottom-up liveness matching `ReplicaState::compute_liveness`.
        let alive_hl: Vec<bool> = highlights
            .iter()
            .map(|h| h.evaluate_intrinsic().is_intrinsically_alive())
            .collect();
        let alive_bm: Vec<bool> = bookmarks
            .iter()
            .map(|b| b.evaluate_intrinsic().is_intrinsically_alive())
            .collect();
        let alive_vw: Vec<bool> = vocab_words
            .iter()
            .map(|v| v.evaluate_intrinsic().is_intrinsically_alive())
            .collect();
        let mut alive_msgs_by_chat: BTreeMap<String, Vec<bool>> = BTreeMap::new();
        let mut alive_chats: Vec<bool> = Vec::with_capacity(chats.len());
        for chat in &chats {
            let msgs = chat_messages_by_chat.get(&chat.id).map(Vec::as_slice).unwrap_or(&[]);
            let msg_flags: Vec<bool> = msgs
                .iter()
                .map(|m| m.evaluate_intrinsic().is_intrinsically_alive())
                .collect();
            let has_alive_msg = msg_flags.iter().any(|&a| a);
            alive_chats.push(chat.evaluate_intrinsic().is_intrinsically_alive() || has_alive_msg);
            alive_msgs_by_chat.insert(chat.id.clone(), msg_flags);
        }
        let alive_memberships: Vec<bool> = memberships.iter().map(|m| m.is_present()).collect();

        let book_is_alive = book
            .evaluate_intrinsic(reading_state.as_ref())
            .is_intrinsically_alive()
            || alive_hl.iter().any(|&a| a)
            || alive_bm.iter().any(|&a| a)
            || alive_vw.iter().any(|&a| a)
            || alive_chats.iter().any(|&a| a)
            || alive_memberships.iter().any(|&a| a);
        if !book_is_alive {
            return Ok(false);
        }

        // 1. Book lifecycle
        let book_covered = book.covered_fields(reading_state.as_ref());
        let book_author = self.alloc_author()?;
        let book_cand = book
            .lifecycle
            .author_superseding_all(book_author, LifecycleState::deleted(book_covered))
            .map_err(|e| to_app_err("delete book lifecycle", e))?;
        self.save_book(tx, &book, true)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            book_id,
            "",
            "lifecycle",
            book_cand.author,
            &book_cand.supersedes,
        )?;

        // 2. Alive highlights (ascending id)
        for (hl, &is_alive) in highlights.iter_mut().zip(&alive_hl) {
            if !is_alive {
                continue;
            }
            let covered = hl.covered_fields();
            let author = self.alloc_author()?;
            let cand = hl
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))
                .map_err(|e| to_app_err("delete highlight lifecycle", e))?;
            self.save_highlight(tx, hl)?;
            self.record_dirty_field(
                tx,
                SyncDomain::Highlights,
                &hl.id,
                "",
                "lifecycle",
                cand.author,
                &cand.supersedes,
            )?;
        }

        // 3. Alive bookmarks (ascending id)
        for (bm, &is_alive) in bookmarks.iter_mut().zip(&alive_bm) {
            if !is_alive {
                continue;
            }
            let covered = bm.covered_fields();
            let author = self.alloc_author()?;
            let cand = bm
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))
                .map_err(|e| to_app_err("delete bookmark lifecycle", e))?;
            self.save_bookmark(tx, bm)?;
            self.record_dirty_field(
                tx,
                SyncDomain::Bookmarks,
                &bm.id,
                "",
                "lifecycle",
                cand.author,
                &cand.supersedes,
            )?;
        }

        // 4. Alive vocab words (ascending id)
        for (vw, &is_alive) in vocab_words.iter_mut().zip(&alive_vw) {
            if !is_alive {
                continue;
            }
            let covered = vw.covered_fields();
            let author = self.alloc_author()?;
            let cand = vw
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))
                .map_err(|e| to_app_err("delete vocab lifecycle", e))?;
            self.save_vocab(tx, vw)?;
            self.record_dirty_field(
                tx,
                SyncDomain::VocabWords,
                &vw.id,
                "",
                "lifecycle",
                cand.author,
                &cand.supersedes,
            )?;
        }

        // 5. Alive chats (ascending id), each followed by its alive messages (ascending id)
        for (chat, &is_alive) in chats.iter_mut().zip(&alive_chats) {
            if !is_alive {
                continue;
            }
            let covered = chat.covered_fields();
            let author = self.alloc_author()?;
            let cand = chat
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))
                .map_err(|e| to_app_err("delete chat lifecycle", e))?;
            self.save_chat(tx, chat)?;
            self.record_dirty_field(
                tx,
                SyncDomain::Chats,
                &chat.id,
                "",
                "lifecycle",
                cand.author,
                &cand.supersedes,
            )?;

            if let Some(msgs) = chat_messages_by_chat.get_mut(&chat.id) {
                let flags = &alive_msgs_by_chat[&chat.id];
                for (msg, &msg_alive) in msgs.iter_mut().zip(flags) {
                    if !msg_alive {
                        continue;
                    }
                    let msg_covered = msg.covered_fields();
                    let msg_author = self.alloc_author()?;
                    let msg_cand = msg
                        .lifecycle
                        .author_superseding_all(msg_author, LifecycleState::deleted(msg_covered))
                        .map_err(|e| to_app_err("delete chat_message lifecycle", e))?;
                    self.save_chat_message(tx, msg)?;
                    self.record_dirty_field(
                        tx,
                        SyncDomain::ChatMessages,
                        &msg.id,
                        "",
                        "lifecycle",
                        msg_cand.author,
                        &msg_cand.supersedes,
                    )?;
                }
            }
        }

        // 6. Currently-present collection memberships (ascending collection_id)
        for (m, &is_present) in memberships.iter_mut().zip(&alive_memberships) {
            if !is_present {
                continue;
            }
            let author = self.alloc_author()?;
            let cand = m
                .state
                .author_superseding_all(author, MembershipState::Removed)
                .map_err(|e| to_app_err("remove membership on book delete", e))?;
            self.save_membership(tx, m)?;
            self.record_dirty_field(
                tx,
                SyncDomain::CollectionMemberships,
                &m.collection_id,
                &m.book_id,
                "state",
                cand.author,
                &cand.supersedes,
            )?;
        }

        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Highlights & Bookmarks
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn record_highlight_created(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        book_id: &str,
        cfi_range: &str,
        color: &str,
        note: Option<&str>,
        text_content: Option<&str>,
        created_at: i64,
    ) -> AppResult<bool> {
        if !self.ensure_book_parent_for_child(tx, book_id)? {
            return Ok(false);
        }
        let empty = VersionVector::new();
        let lifecycle_author = self.alloc_author()?;
        let color_author = self.alloc_author()?;
        let (note_reg, note_author) = if let Some(note_text) = note {
            let a = self.alloc_author()?;
            let reg = FieldRegister::from_candidate(
                FieldCandidate::new(Some(note_text.to_string()), a, empty.clone())
                    .map_err(|e| to_app_err("highlight note", e))?,
            )
            .map_err(|e| to_app_err("highlight note register", e))?;
            (reg, Some(a))
        } else {
            (FieldRegister::new(), None)
        };

        let record = HighlightRecord {
            id: id.to_string(),
            book_id: book_id.to_string(),
            cfi_range: cfi_range.to_string(),
            text_content: text_content.map(str::to_string),
            created_at: Some(created_at),
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("highlight lifecycle", e))?,
            )
            .map_err(|e| to_app_err("highlight lifecycle register", e))?,
            color: FieldRegister::from_candidate(
                FieldCandidate::new(color.to_string(), color_author, empty.clone())
                    .map_err(|e| to_app_err("highlight color", e))?,
            )
            .map_err(|e| to_app_err("highlight color register", e))?,
            note: note_reg,
        };
        self.save_highlight(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            id,
            "",
            "color",
            color_author,
            &empty,
        )?;
        if let Some(a) = note_author {
            self.record_dirty_field(tx, SyncDomain::Highlights, id, "", "note", a, &empty)?;
        }
        Ok(true)
    }

    pub fn record_highlight_color(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        color: String,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_highlight(tx, id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .color
            .effective_register(covered.get("color"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == color {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .color
            .author_superseding_all(author, color)
            .map_err(|e| to_app_err("record_highlight_color", e))?;
        self.save_highlight(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            id,
            "",
            "color",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_highlight_note(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        note: Option<String>,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_highlight(tx, id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .note
            .effective_register(covered.get("note"))
            .grouped_values();
        match groups.len() {
            0 if note.is_none() => return Ok(false),
            1 if groups[0].value == note => return Ok(false),
            n if n > 1 => {
                return Err(AppError::Other(format!(
                    "unresolved conflict on highlight.note for {id}"
                )));
            }
            _ => {}
        }
        let author = self.alloc_author()?;
        let cand = record
            .note
            .author_superseding_all(author, note)
            .map_err(|e| to_app_err("record_highlight_note", e))?;
        self.save_highlight(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            id,
            "",
            "note",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_highlight_deleted(&mut self, tx: &Transaction<'_>, id: &str) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_highlight(tx, id)? else {
            return Ok(false);
        };
        if !record.evaluate_intrinsic().is_intrinsically_alive() {
            return Ok(false);
        }
        let covered = record.covered_fields();
        let author = self.alloc_author()?;
        let cand = record
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))
            .map_err(|e| to_app_err("record_highlight_deleted", e))?;
        self.save_highlight(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_bookmark_created(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        book_id: &str,
        cfi: &str,
        label: Option<&str>,
        created_at: i64,
    ) -> AppResult<bool> {
        if !self.ensure_book_parent_for_child(tx, book_id)? {
            return Ok(false);
        }
        let empty = VersionVector::new();
        let lifecycle_author = self.alloc_author()?;
        let (label_reg, label_author) = if let Some(label_text) = label {
            let a = self.alloc_author()?;
            let reg = FieldRegister::from_candidate(
                FieldCandidate::new(Some(label_text.to_string()), a, empty.clone())
                    .map_err(|e| to_app_err("bookmark label", e))?,
            )
            .map_err(|e| to_app_err("bookmark label register", e))?;
            (reg, Some(a))
        } else {
            (FieldRegister::new(), None)
        };

        let record = BookmarkRecord {
            id: id.to_string(),
            book_id: book_id.to_string(),
            cfi: cfi.to_string(),
            created_at,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("bookmark lifecycle", e))?,
            )
            .map_err(|e| to_app_err("bookmark lifecycle register", e))?,
            label: label_reg,
        };
        self.save_bookmark(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Bookmarks,
            id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        if let Some(a) = label_author {
            self.record_dirty_field(tx, SyncDomain::Bookmarks, id, "", "label", a, &empty)?;
        }
        Ok(true)
    }

    pub fn record_bookmark_deleted(&mut self, tx: &Transaction<'_>, id: &str) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_bookmark(tx, id)? else {
            return Ok(false);
        };
        if !record.evaluate_intrinsic().is_intrinsically_alive() {
            return Ok(false);
        }
        let covered = record.covered_fields();
        let author = self.alloc_author()?;
        let cand = record
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))
            .map_err(|e| to_app_err("record_bookmark_deleted", e))?;
        self.save_bookmark(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Bookmarks,
            id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Vocabulary
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn record_vocab_created(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        book_id: &str,
        word: &str,
        definition: &str,
        context_sentence: Option<&str>,
        context_explanation: Option<&str>,
        cfi: Option<&str>,
        mastery: VocabMastery,
        next_review_at: Option<i64>,
        base_review_count: u64,
        created_at: i64,
    ) -> AppResult<bool> {
        if !self.ensure_book_parent_for_child(tx, book_id)? {
            return Ok(false);
        }
        let empty = VersionVector::new();
        let lifecycle_author = self.alloc_author()?;
        let schedule_author = self.alloc_author()?;

        let record = VocabWordRecord {
            id: id.to_string(),
            book_id: book_id.to_string(),
            word: word.to_string(),
            definition: definition.to_string(),
            context_sentence: context_sentence.map(str::to_string),
            context_explanation: context_explanation.map(str::to_string),
            cfi: cfi.map(str::to_string),
            created_at,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("vocab lifecycle", e))?,
            )
            .map_err(|e| to_app_err("vocab lifecycle register", e))?,
            schedule: FieldRegister::from_candidate(
                FieldCandidate::new(
                    VocabSchedule {
                        mastery,
                        next_review_at,
                    },
                    schedule_author,
                    empty.clone(),
                )
                .map_err(|e| to_app_err("vocab schedule", e))?,
            )
            .map_err(|e| to_app_err("vocab schedule register", e))?,
            reviews: ReviewCounter::new(base_review_count),
        };
        self.save_vocab(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::VocabWords,
            id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        self.record_dirty_field(
            tx,
            SyncDomain::VocabWords,
            id,
            "",
            "schedule",
            schedule_author,
            &empty,
        )?;
        Ok(true)
    }

    pub fn record_vocab_reviewed(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        mastery: VocabMastery,
        next_review_at: Option<i64>,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_vocab(tx, id)? else {
            return Ok(false);
        };
        let author = self.alloc_author()?;
        record
            .reviews
            .increment(author.writer, id)
            .map_err(|e| to_app_err("vocab review increment", e))?;
        let cand = record
            .schedule
            .author_superseding_all(
                author,
                VocabSchedule {
                    mastery,
                    next_review_at,
                },
            )
            .map_err(|e| to_app_err("vocab review schedule", e))?;
        self.save_vocab(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::VocabWords,
            id,
            "",
            "schedule",
            cand.author,
            &cand.supersedes,
        )?;
        self.record_dirty_review(tx, id, cand.author)?;
        Ok(true)
    }

    pub fn record_vocab_deleted(&mut self, tx: &Transaction<'_>, id: &str) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_vocab(tx, id)? else {
            return Ok(false);
        };
        if !record.evaluate_intrinsic().is_intrinsically_alive() {
            return Ok(false);
        }
        let covered = record.covered_fields();
        let author = self.alloc_author()?;
        let cand = record
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))
            .map_err(|e| to_app_err("record_vocab_deleted", e))?;
        self.save_vocab(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::VocabWords,
            id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Collections & Memberships
    // -------------------------------------------------------------------------

    pub fn record_collection_created(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        name: &str,
        sort_order: i32,
        created_at: i64,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let empty = VersionVector::new();
        let lifecycle_author = self.alloc_author()?;
        let name_author = self.alloc_author()?;
        let order_author = self.alloc_author()?;

        let record = CollectionRecord {
            id: id.to_string(),
            created_at,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("collection lifecycle", e))?,
            )
            .map_err(|e| to_app_err("collection lifecycle register", e))?,
            name: FieldRegister::from_candidate(
                FieldCandidate::new(name.to_string(), name_author, empty.clone())
                    .map_err(|e| to_app_err("collection name", e))?,
            )
            .map_err(|e| to_app_err("collection name register", e))?,
            sort_order: FieldRegister::from_candidate(
                FieldCandidate::new(sort_order, order_author, empty.clone())
                    .map_err(|e| to_app_err("collection sort_order", e))?,
            )
            .map_err(|e| to_app_err("collection sort_order register", e))?,
        };
        self.save_collection(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            id,
            "",
            "name",
            name_author,
            &empty,
        )?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            id,
            "",
            "sort_order",
            order_author,
            &empty,
        )?;
        Ok(true)
    }

    pub fn record_collection_renamed(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        name: String,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_collection(tx, id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .name
            .effective_register(covered.get("name"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == name {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .name
            .author_superseding_all(author, name)
            .map_err(|e| to_app_err("record_collection_renamed", e))?;
        self.save_collection(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            id,
            "",
            "name",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_collection_sort_order(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        sort_order: i32,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_collection(tx, id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .sort_order
            .effective_register(covered.get("sort_order"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == sort_order {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .sort_order
            .author_superseding_all(author, sort_order)
            .map_err(|e| to_app_err("record_collection_sort_order", e))?;
        self.save_collection(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            id,
            "",
            "sort_order",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_collection_deleted(
        &mut self,
        tx: &Transaction<'_>,
        collection_id: &str,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut collection) = Self::load_collection(tx, collection_id)? else {
            return Ok(false);
        };
        let mut memberships: Vec<CollectionMembershipRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_collection_memberships
                 WHERE collection_id = ?1 ORDER BY book_id ASC",
            )?;
            let raws = stmt
                .query_map(params![collection_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| {
                    serde_json::from_str(&raw).map_err(|e| to_app_err("parse membership", e))
                })
                .collect::<AppResult<Vec<_>>>()?
        };

        let present_flags: Vec<bool> = memberships.iter().map(|m| m.is_present()).collect();
        let col_alive = collection.evaluate_intrinsic().is_intrinsically_alive()
            || present_flags.iter().any(|&p| p);
        if !col_alive {
            return Ok(false);
        }

        let covered = collection.covered_fields();
        let author = self.alloc_author()?;
        let cand = collection
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))
            .map_err(|e| to_app_err("delete collection lifecycle", e))?;
        self.save_collection(tx, &collection)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            collection_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;

        for (m, &is_present) in memberships.iter_mut().zip(&present_flags) {
            if !is_present {
                continue;
            }
            let rm_author = self.alloc_author()?;
            let rm_cand = m
                .state
                .author_superseding_all(rm_author, MembershipState::Removed)
                .map_err(|e| to_app_err("remove membership on collection delete", e))?;
            self.save_membership(tx, m)?;
            self.record_dirty_field(
                tx,
                SyncDomain::CollectionMemberships,
                &m.collection_id,
                &m.book_id,
                "state",
                rm_cand.author,
                &rm_cand.supersedes,
            )?;
        }

        Ok(true)
    }

    pub fn record_membership_added(
        &mut self,
        tx: &Transaction<'_>,
        collection_id: &str,
        book_id: &str,
    ) -> AppResult<bool> {
        if !self.ensure_membership_parents(tx, collection_id, book_id)? {
            return Ok(false);
        }
        let mut record = match Self::load_membership(tx, collection_id, book_id)? {
            Some(existing) => {
                if existing.is_present() {
                    return Ok(false);
                }
                existing
            }
            None => CollectionMembershipRecord {
                collection_id: collection_id.to_string(),
                book_id: book_id.to_string(),
                state: FieldRegister::new(),
            },
        };
        let author = self.alloc_author()?;
        let cand = record
            .state
            .author_superseding_all(author, MembershipState::Present)
            .map_err(|e| to_app_err("record_membership_added", e))?;
        self.save_membership(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::CollectionMemberships,
            collection_id,
            book_id,
            "state",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_membership_removed(
        &mut self,
        tx: &Transaction<'_>,
        collection_id: &str,
        book_id: &str,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_membership(tx, collection_id, book_id)? else {
            return Ok(false);
        };
        if !record.is_present() {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .state
            .author_superseding_all(author, MembershipState::Removed)
            .map_err(|e| to_app_err("record_membership_removed", e))?;
        self.save_membership(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::CollectionMemberships,
            collection_id,
            book_id,
            "state",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Chats & Messages
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn record_chat_created(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        book_id: &str,
        title: &str,
        model: Option<&str>,
        pinned: bool,
        metadata: Option<&str>,
        created_at: i64,
    ) -> AppResult<bool> {
        if !self.ensure_book_parent_for_child(tx, book_id)? {
            return Ok(false);
        }
        let empty = VersionVector::new();
        let lifecycle_author = self.alloc_author()?;
        let title_author = self.alloc_author()?;
        let pinned_author = self.alloc_author()?;

        let record = ChatRecord {
            id: id.to_string(),
            book_id: book_id.to_string(),
            model: model.map(str::to_string),
            metadata: metadata.map(str::to_string),
            created_at,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("chat lifecycle", e))?,
            )
            .map_err(|e| to_app_err("chat lifecycle register", e))?,
            title: FieldRegister::from_candidate(
                FieldCandidate::new(title.to_string(), title_author, empty.clone())
                    .map_err(|e| to_app_err("chat title", e))?,
            )
            .map_err(|e| to_app_err("chat title register", e))?,
            pinned: FieldRegister::from_candidate(
                FieldCandidate::new(pinned, pinned_author, empty.clone())
                    .map_err(|e| to_app_err("chat pinned", e))?,
            )
            .map_err(|e| to_app_err("chat pinned register", e))?,
        };
        self.save_chat(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Chats,
            id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        self.record_dirty_field(tx, SyncDomain::Chats, id, "", "title", title_author, &empty)?;
        self.record_dirty_field(tx, SyncDomain::Chats, id, "", "pinned", pinned_author, &empty)?;
        Ok(true)
    }

    pub fn record_chat_renamed(
        &mut self,
        tx: &Transaction<'_>,
        chat_id: &str,
        title: String,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_chat(tx, chat_id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .title
            .effective_register(covered.get("title"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == title {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .title
            .author_superseding_all(author, title)
            .map_err(|e| to_app_err("record_chat_renamed", e))?;
        self.save_chat(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Chats,
            chat_id,
            "",
            "title",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_chat_pinned(
        &mut self,
        tx: &Transaction<'_>,
        chat_id: &str,
        pinned: bool,
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_chat(tx, chat_id)? else {
            return Ok(false);
        };
        let covered = carried_coverage(&record.lifecycle);
        let groups = record
            .pinned
            .effective_register(covered.get("pinned"))
            .grouped_values();
        if groups.len() == 1 && groups[0].value == pinned {
            return Ok(false);
        }
        let author = self.alloc_author()?;
        let cand = record
            .pinned
            .author_superseding_all(author, pinned)
            .map_err(|e| to_app_err("record_chat_pinned", e))?;
        self.save_chat(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Chats,
            chat_id,
            "",
            "pinned",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_chat_deleted(&mut self, tx: &Transaction<'_>, chat_id: &str) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut chat) = Self::load_chat(tx, chat_id)? else {
            return Ok(false);
        };
        let mut msgs: Vec<ChatMessageRecord> = {
            let mut stmt = tx.prepare(
                "SELECT record_json FROM sync_chat_messages WHERE chat_id = ?1 ORDER BY id ASC",
            )?;
            let raws = stmt
                .query_map(params![chat_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(|raw| serde_json::from_str(&raw).map_err(|e| to_app_err("parse msg", e)))
                .collect::<AppResult<Vec<_>>>()?
        };

        let alive_msgs: Vec<bool> = msgs
            .iter()
            .map(|m| m.evaluate_intrinsic().is_intrinsically_alive())
            .collect();
        let chat_alive =
            chat.evaluate_intrinsic().is_intrinsically_alive() || alive_msgs.iter().any(|&a| a);
        if !chat_alive {
            return Ok(false);
        }

        let covered = chat.covered_fields();
        let author = self.alloc_author()?;
        let cand = chat
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))
            .map_err(|e| to_app_err("delete chat lifecycle", e))?;
        self.save_chat(tx, &chat)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Chats,
            chat_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;

        for (msg, &is_alive) in msgs.iter_mut().zip(&alive_msgs) {
            if !is_alive {
                continue;
            }
            let msg_covered = msg.covered_fields();
            let msg_author = self.alloc_author()?;
            let msg_cand = msg
                .lifecycle
                .author_superseding_all(msg_author, LifecycleState::deleted(msg_covered))
                .map_err(|e| to_app_err("delete chat_message lifecycle", e))?;
            self.save_chat_message(tx, msg)?;
            self.record_dirty_field(
                tx,
                SyncDomain::ChatMessages,
                &msg.id,
                "",
                "lifecycle",
                msg_cand.author,
                &msg_cand.supersedes,
            )?;
        }

        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_chat_message_created(
        &mut self,
        tx: &Transaction<'_>,
        id: &str,
        chat_id: &str,
        role: &str,
        content: &str,
        context: Option<&str>,
        metadata: Option<&str>,
        created_at: i64,
    ) -> AppResult<Option<u64>> {
        if !self.ensure_chat_parent_for_message(tx, chat_id)? {
            return Ok(None);
        }
        let max_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(msg_order), 0) FROM sync_chat_messages WHERE chat_id = ?1",
            params![chat_id],
            |r| r.get(0),
        )?;
        if max_order < 0 {
            return Err(AppError::Other("negative chat msg_order".into()));
        }
        let next_order_i64 = max_order
            .checked_add(1)
            .ok_or_else(|| AppError::Other(MergeError::InvalidMessageOrder(0).to_string()))?;
        let order = u64::try_from(next_order_i64)
            .map_err(|_| AppError::Other(MergeError::InvalidMessageOrder(0).to_string()))?;

        let empty = VersionVector::new();
        let lifecycle_author = self.alloc_author()?;
        let record = ChatMessageRecord {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            context: context.map(str::to_string),
            metadata: metadata.map(str::to_string),
            order,
            created_at,
            lifecycle: FieldRegister::from_candidate(
                FieldCandidate::new(LifecycleState::alive(), lifecycle_author, empty.clone())
                    .map_err(|e| to_app_err("chat_message lifecycle", e))?,
            )
            .map_err(|e| to_app_err("chat_message lifecycle register", e))?,
        };
        record
            .validate()
            .map_err(|e| to_app_err("chat_message validate", e))?;
        self.save_chat_message(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::ChatMessages,
            id,
            "",
            "lifecycle",
            lifecycle_author,
            &empty,
        )?;
        Ok(Some(order))
    }
}

/// Run a synced mutation inside `BEGIN IMMEDIATE`, ensuring migration 015 and
/// local writer identity before taking the write lock and rolling back both
/// visible rows and local sync history atomically on error.
pub fn with_synced_tx<T, F>(db: &Db, mut f: F) -> AppResult<T>
where
    F: FnMut(&Transaction<'_>, &mut SyncTxContext) -> AppResult<T>,
{
    for attempt in 0..4 {
        let guard = prepare_write_guard(db)?;
        let now = chrono::Utc::now().timestamp_millis();

        enum Outcome<T> {
            Done(T, bool),
            RetryIdentity,
        }

        let res = db.with_tx(|tx| {
            ensure_sync_schema_ready_on(tx)?;
            let Some(state) = load_local_state_opt_on(tx)? else {
                return Ok(Outcome::RetryIdentity);
            };
            if state.install_token != guard.expected_install_token {
                return Ok(Outcome::RetryIdentity);
            }
            let mut ctx = SyncTxContext::new(state, now);
            let out = f(tx, &mut ctx)?;
            let recorded_dirty = ctx.state_dirty;
            ctx.flush(tx)?;
            Ok(Outcome::Done(out, recorded_dirty))
        })?;

        match res {
            Outcome::Done(val, recorded_dirty) => {
                if recorded_dirty {
                    db.notify_local_sync_edit();
                }
                return Ok(val);
            }
            Outcome::RetryIdentity => {
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    Err(AppError::Other(
        "sync write contended with concurrent identity rotation".into(),
    ))
}

// -----------------------------------------------------------------------------
// Initial capture & local disconnect/reconnect lifecycle
// -----------------------------------------------------------------------------

/// Phase 1 of initial capture: transition `Inactive -> Capturing`, seed any
/// existing collections (which need no file hashing), and return the sorted
/// list of book IDs still needing out-of-lock hashing and seeding.
///
/// Idempotent: calling when already `Active` or `Disconnected` returns an empty
/// list without altering existing history; calling after a crash mid-capture
/// resumes cleanly with only the remaining uncaptured books.
pub fn begin_initial_capture(db: &Db) -> AppResult<Vec<String>> {
    ensure_or_rotate_identity(db)?;
    with_synced_tx(db, |tx, ctx| {
        if matches!(
            ctx.capture_state(),
            CaptureState::Active | CaptureState::Disconnected
        ) {
            return Ok(Vec::new());
        }

        if ctx.capture_state() == CaptureState::Inactive {
            ctx.state.capture_state = CaptureState::Capturing;
            ctx.state_dirty = true;
        }

        // Seed existing collections immediately so concurrent collection edits,
        // reorders, and deletes during book hashing always update live history.
        let unseeded_collections: Vec<(String, String, i32, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT id, name, sort_order, created_at
                 FROM collections
                 WHERE id NOT IN (SELECT id FROM sync_collections)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for (id, name, sort_order, created_at) in unseeded_collections {
            ctx.record_collection_created(tx, &id, &name, sort_order, created_at)?;
        }

        let book_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM books
                 WHERE id NOT IN (SELECT id FROM sync_books)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        Ok(book_ids)
    })
}

struct BookFileRow {
    format: String,
    file_path: String,
    cover_path: Option<String>,
    cover_data: Option<Vec<u8>>,
}

struct LiveBookRow {
    title: String,
    author: String,
    description: Option<String>,
    format: String,
    genre: Option<String>,
    status: String,
    progress: i32,
    current_cfi: Option<String>,
    created_at: i64,
}

struct LiveHighlightRow {
    id: String,
    cfi_range: String,
    color: String,
    note: Option<String>,
    text_content: Option<String>,
    created_at: i64,
}

struct LiveVocabRow {
    id: String,
    word: String,
    definition: String,
    context_sentence: Option<String>,
    context_explanation: Option<String>,
    cfi: Option<String>,
    mastery: String,
    review_count: i64,
    next_review_at: Option<i64>,
    created_at: i64,
}

struct LiveChatRow {
    id: String,
    title: String,
    model: Option<String>,
    pinned: bool,
    metadata: Option<String>,
    created_at: i64,
}

struct LiveChatMessageRow {
    id: String,
    role: String,
    content: String,
    context: Option<String>,
    metadata: Option<String>,
    created_at: i64,
}

/// Phase 2 of initial capture for one book: hash the book file and cover bytes
/// OUTSIDE the SQLite write lock, then atomically re-read the live book row and
/// all of its descendants inside `BEGIN IMMEDIATE` so interleaved edits during
/// hashing are never lost.
pub fn capture_initial_book(db: &Db, book_id: &str) -> AppResult<bool> {
    // Phase 2a: read file/cover metadata via read_conn (no write lock).
    let file_info: Option<BookFileRow> = {
        let conn = db.reader();
        ensure_sync_schema_ready_on(&conn)?;
        let already: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_books WHERE id = ?1)",
            params![book_id],
            |r| r.get(0),
        )?;
        if already {
            return Ok(false);
        }
        conn.query_row(
            "SELECT format, file_path, cover_path, cover_data FROM books WHERE id = ?1",
            params![book_id],
            |r| {
                Ok(BookFileRow {
                    format: r.get(0)?,
                    file_path: r.get(1)?,
                    cover_path: r.get(2)?,
                    cover_data: r.get(3)?,
                })
            },
        )
        .optional()?
    };

    let Some(file_info) = file_info else {
        // Book was deleted concurrently before capture reached it.
        return Ok(false);
    };

    // Phase 2b: stream-hash book file and cover bytes OUTSIDE the write lock.
    let format = parse_book_format(&file_info.format);
    let abs_file = db.resolve_path(&file_info.file_path);
    if !abs_file.exists() {
        return Err(AppError::Other(format!(
            "Missing local book file during initial capture for book {book_id}: {}",
            abs_file.display()
        )));
    }
    let file_ref = content_ref_from_file(&abs_file, book_media_type(format))?;

    let cover_bytes = match file_info.cover_data.filter(|b| !b.is_empty()) {
        Some(bytes) => Some(bytes),
        None => match file_info.cover_path.as_deref() {
            Some(cp) if cp != "none" && !cp.is_empty() => {
                let abs_cover = db.resolve_path(cp);
                fs::read(&abs_cover).ok().filter(|b| !b.is_empty())
            }
            _ => None,
        },
    };
    let cover_ref = cover_ref_from_bytes(cover_bytes.as_deref())?;

    // Phase 2c: short BEGIN IMMEDIATE transaction re-reading live state so any
    // interleaved edit made while hashing is captured verbatim.
    with_synced_tx(db, |tx, ctx| {
        if !ctx.is_recording()
            || SyncTxContext::book_capture_status(tx, book_id)? != CapturedParentStatus::NotSeeded
        {
            return Ok(false);
        }

        let live_book: Option<LiveBookRow> = tx
            .query_row(
                "SELECT title, author, description, format, genre, status, progress, current_cfi, created_at
                 FROM books WHERE id = ?1",
                params![book_id],
                |r| {
                    Ok(LiveBookRow {
                        title: r.get(0)?,
                        author: r.get(1)?,
                        description: r.get(2)?,
                        format: r.get(3)?,
                        genre: r.get(4)?,
                        status: r.get(5)?,
                        progress: r.get(6)?,
                        current_cfi: r.get(7)?,
                        created_at: r.get(8)?,
                    })
                },
            )
            .optional()?;

        let Some(live_book) = live_book else {
            // Deleted concurrently between hashing and commit.
            return Ok(false);
        };

        let initial_position =
            normalize_reading_position(&live_book.status, live_book.progress, live_book.current_cfi)?;
        ctx.record_book_created(
            tx,
            BookCreateInput {
                id: book_id,
                format: parse_book_format(&live_book.format),
                file_ref: file_ref.clone(),
                cover_ref: cover_ref.clone(),
                created_at: live_book.created_at,
                title: &live_book.title,
                author: &live_book.author,
                description: live_book.description.as_deref(),
                genre: live_book.genre.as_deref(),
                initial_position,
            },
        )?;

        // Seed existing highlights for this book.
        let highlights: Vec<LiveHighlightRow> = {
            let mut stmt = tx.prepare(
                "SELECT id, cfi_range, color, note, text_content, created_at
                 FROM highlights
                 WHERE book_id = ?1 AND id NOT IN (SELECT id FROM sync_highlights)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![book_id], |r| {
                    Ok(LiveHighlightRow {
                        id: r.get(0)?,
                        cfi_range: r.get(1)?,
                        color: r.get(2)?,
                        note: r.get(3)?,
                        text_content: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for hl in highlights {
            ctx.record_highlight_created(
                tx,
                &hl.id,
                book_id,
                &hl.cfi_range,
                &hl.color,
                hl.note.as_deref(),
                hl.text_content.as_deref(),
                hl.created_at,
            )?;
        }

        // Seed existing bookmarks for this book.
        let bookmarks: Vec<(String, String, Option<String>, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT id, cfi, label, created_at
                 FROM bookmarks
                 WHERE book_id = ?1 AND id NOT IN (SELECT id FROM sync_bookmarks)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![book_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for (id, cfi, label, bm_created_at) in bookmarks {
            ctx.record_bookmark_created(tx, &id, book_id, &cfi, label.as_deref(), bm_created_at)?;
        }

        // Seed existing vocab words for this book.
        let vocab_rows: Vec<LiveVocabRow> = {
            let mut stmt = tx.prepare(
                "SELECT id, word, definition, context_sentence, context_explanation, cfi,
                        mastery, review_count, next_review_at, created_at
                 FROM vocab_words
                 WHERE book_id = ?1 AND id NOT IN (SELECT id FROM sync_vocab_words)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![book_id], |r| {
                    Ok(LiveVocabRow {
                        id: r.get(0)?,
                        word: r.get(1)?,
                        definition: r.get(2)?,
                        context_sentence: r.get(3)?,
                        context_explanation: r.get(4)?,
                        cfi: r.get(5)?,
                        mastery: r.get(6)?,
                        review_count: r.get(7)?,
                        next_review_at: r.get(8)?,
                        created_at: r.get(9)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for vw in vocab_rows {
            let mastery = parse_vocab_mastery(&vw.mastery).unwrap_or(VocabMastery::New);
            ctx.record_vocab_created(
                tx,
                &vw.id,
                book_id,
                &vw.word,
                &vw.definition,
                vw.context_sentence.as_deref(),
                vw.context_explanation.as_deref(),
                vw.cfi.as_deref(),
                mastery,
                vw.next_review_at,
                vw.review_count.max(0) as u64,
                vw.created_at,
            )?;
        }

        // Seed existing chats and their messages for this book.
        let chats: Vec<LiveChatRow> = {
            let mut stmt = tx.prepare(
                "SELECT id, title, model, pinned, metadata, created_at
                 FROM chats
                 WHERE book_id = ?1 AND id NOT IN (SELECT id FROM sync_chats)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![book_id], |r| {
                    Ok(LiveChatRow {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        model: r.get(2)?,
                        pinned: r.get::<_, i64>(3)? != 0,
                        metadata: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for chat in chats {
            ctx.record_chat_created(
                tx,
                &chat.id,
                book_id,
                &chat.title,
                chat.model.as_deref(),
                chat.pinned,
                chat.metadata.as_deref(),
                chat.created_at,
            )?;

            let msgs: Vec<LiveChatMessageRow> = {
                let mut stmt = tx.prepare(
                    "SELECT id, role, content, context, metadata, created_at
                     FROM chat_messages
                     WHERE chat_id = ?1 AND id NOT IN (SELECT id FROM sync_chat_messages)
                     ORDER BY created_at ASC, rowid ASC",
                )?;
                let rows = stmt
                    .query_map(params![chat.id], |r| {
                        Ok(LiveChatMessageRow {
                            id: r.get(0)?,
                            role: r.get(1)?,
                            content: r.get(2)?,
                            context: r.get(3)?,
                            metadata: r.get(4)?,
                            created_at: r.get(5)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for msg in msgs {
                ctx.record_chat_message_created(
                    tx,
                    &msg.id,
                    &chat.id,
                    &msg.role,
                    &msg.content,
                    msg.context.as_deref(),
                    msg.metadata.as_deref(),
                    msg.created_at,
                )?;
            }
        }

        // Seed collection memberships for this book (only for live captured collections).
        let collection_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT cb.collection_id
                 FROM collection_books cb
                 INNER JOIN collections c ON c.id = cb.collection_id
                 INNER JOIN sync_collections sc ON sc.id = cb.collection_id
                 WHERE cb.book_id = ?1
                 ORDER BY cb.collection_id ASC",
            )?;
            let rows = stmt
                .query_map(params![book_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for collection_id in collection_ids {
            ctx.record_membership_added(tx, &collection_id, book_id)?;
        }

        Ok(true)
    })
}

/// Phase 3 of initial capture: capture any remaining unseeded books or
/// collections and atomically transition `Capturing -> Active`.
pub fn finish_initial_capture(db: &Db) -> AppResult<LocalSyncState> {
    loop {
        let remaining_books: Vec<String> = {
            let conn = db.reader();
            ensure_sync_schema_ready_on(&conn)?;
            let mut stmt = conn.prepare(
                "SELECT id FROM books
                 WHERE id NOT IN (SELECT id FROM sync_books)
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        for book_id in remaining_books {
            capture_initial_book(db, &book_id)?;
        }

        let done = with_synced_tx(db, |tx, ctx| {
            if matches!(
                ctx.capture_state(),
                CaptureState::Active | CaptureState::Disconnected
            ) {
                return Ok(Some(ctx.state.clone()));
            }
            if ctx.capture_state() == CaptureState::Inactive {
                return Err(AppError::Other(
                    "finish_initial_capture called before begin_initial_capture".into(),
                ));
            }

            // Re-check inside BEGIN IMMEDIATE that no uncaptured books remain.
            let uncaptured_books: i64 = tx.query_row(
                "SELECT COUNT(*) FROM books WHERE id NOT IN (SELECT id FROM sync_books)",
                [],
                |r| r.get(0),
            )?;
            if uncaptured_books > 0 {
                return Ok(None);
            }

            // Seed any collection that arrived without sync_collections (defensive).
            let unseeded_collections: Vec<(String, String, i32, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, name, sort_order, created_at
                     FROM collections
                     WHERE id NOT IN (SELECT id FROM sync_collections)
                     ORDER BY id ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for (id, name, sort_order, created_at) in unseeded_collections {
                ctx.record_collection_created(tx, &id, &name, sort_order, created_at)?;
            }

            ctx.state.capture_state = CaptureState::Active;
            ctx.state_dirty = true;
            Ok(Some(ctx.state.clone()))
        })?;

        if let Some(state) = done {
            return Ok(state);
        }
    }
}

/// Complete one-shot initial capture of an existing local library without
/// holding SQLite's write lock during file hashing.
pub fn capture_initial_library(db: &Db) -> AppResult<LocalSyncState> {
    let book_ids = begin_initial_capture(db)?;
    for book_id in &book_ids {
        capture_initial_book(db, book_id)?;
    }
    finish_initial_capture(db)
}

/// Mark a previously active library as disconnected while continuing to record
/// all local edits and deletions for later reconnect.
pub fn set_disconnected(db: &Db) -> AppResult<LocalSyncState> {
    with_synced_tx(db, |_tx, ctx| {
        match ctx.capture_state() {
            CaptureState::Active => {
                ctx.state.capture_state = CaptureState::Disconnected;
                ctx.state_dirty = true;
            }
            CaptureState::Disconnected => {}
            other => {
                return Err(AppError::Other(format!(
                    "cannot disconnect library in capture_state={}",
                    other.as_str()
                )));
            }
        }
        Ok(ctx.state.clone())
    })
}

/// Transition a disconnected library back to active recording on reconnect.
pub fn set_connected(db: &Db) -> AppResult<LocalSyncState> {
    with_synced_tx(db, |_tx, ctx| {
        match ctx.capture_state() {
            CaptureState::Disconnected => {
                ctx.state.capture_state = CaptureState::Active;
                ctx.state_dirty = true;
            }
            CaptureState::Active => {}
            other => {
                return Err(AppError::Other(format!(
                    "cannot reconnect library in capture_state={}",
                    other.as_str()
                )));
            }
        }
        Ok(ctx.state.clone())
    })
}

// -----------------------------------------------------------------------------
// Inspection, M2b ReplicaState reconstruction, and dirty-revision clearing
// -----------------------------------------------------------------------------

/// Reconstruct the normalized `sync::merge::ReplicaState` from the incremental
/// SQLite history tables inside an existing read or write transaction.
pub(crate) fn load_replica_state_on(tx: &Transaction<'_>) -> AppResult<ReplicaState> {
    ensure_sync_schema_ready_on(tx)?;
    let mut state = ReplicaState::new();

    {
        let mut stmt = tx.prepare("SELECT id, record_json FROM sync_books ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: BookRecord =
                serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_books", e))?;
            state.books.insert(id, rec);
        }
    }

    {
        let mut stmt = tx.prepare(
            "SELECT book_id, record_json FROM sync_reading_states ORDER BY book_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (book_id, raw) in rows {
            let rec: ReadingStateRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_reading_states", e))?;
            state.reading_states.insert(book_id, rec);
        }
    }

    {
        let mut stmt =
            tx.prepare("SELECT id, record_json FROM sync_highlights ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: HighlightRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_highlights", e))?;
            state.highlights.insert(id, rec);
        }
    }

    {
        let mut stmt =
            tx.prepare("SELECT id, record_json FROM sync_bookmarks ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: BookmarkRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_bookmarks", e))?;
            state.bookmarks.insert(id, rec);
        }
    }

    {
        let mut stmt =
            tx.prepare("SELECT id, record_json FROM sync_vocab_words ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: VocabWordRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_vocab_words", e))?;
            state.vocab_words.insert(id, rec);
        }
    }

    {
        let mut stmt =
            tx.prepare("SELECT id, record_json FROM sync_collections ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: CollectionRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_collections", e))?;
            state.collections.insert(id, rec);
        }
    }

    {
        let mut stmt = tx.prepare(
            "SELECT collection_id, book_id, record_json
             FROM sync_collection_memberships
             ORDER BY collection_id ASC, book_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (cid, bid, raw) in rows {
            let rec: CollectionMembershipRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_collection_memberships", e))?;
            state
                .collection_memberships
                .entry(cid)
                .or_default()
                .insert(bid, rec);
        }
    }

    {
        let mut stmt = tx.prepare("SELECT id, record_json FROM sync_chats ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: ChatRecord =
                serde_json::from_str(&raw).map_err(|e| to_app_err("parse sync_chats", e))?;
            state.chats.insert(id, rec);
        }
    }

    {
        let mut stmt =
            tx.prepare("SELECT id, record_json FROM sync_chat_messages ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (id, raw) in rows {
            let rec: ChatMessageRecord = serde_json::from_str(&raw)
                .map_err(|e| to_app_err("parse sync_chat_messages", e))?;
            state.chat_messages.insert(id, rec);
        }
    }

    state
        .normalize()
        .map_err(|e| to_app_err("normalize loaded replica state", e))?;
    Ok(state)
}

/// Upsert a normalized `ReplicaState` into the incremental M3a `sync_*` tables
/// inside an existing `BEGIN IMMEDIATE` transaction without minting local dirty
/// revisions or modifying `sync_local_state`. Used when merging verified remote
/// fork or peer history so subsequent publications retain both branches' edits.
pub(crate) fn persist_replica_state_on(
    tx: &Transaction<'_>,
    state: &ReplicaState,
    now: i64,
) -> AppResult<()> {
    ensure_sync_schema_ready_on(tx)?;
    let projected = state.project();

    for record in state.books.values() {
        let is_deleted = !projected.books.contains_key(&record.id);
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_books", e))?;
        tx.execute(
            "INSERT INTO sync_books (id, record_json, is_deleted, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               record_json = excluded.record_json,
               is_deleted = excluded.is_deleted,
               updated_at = excluded.updated_at",
            params![record.id, json, i64::from(is_deleted), now],
        )?;
    }

    for record in state.reading_states.values() {
        let json = serde_json::to_string(record)
            .map_err(|e| to_app_err("encode sync_reading_states", e))?;
        tx.execute(
            "INSERT INTO sync_reading_states (book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(book_id) DO UPDATE SET
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.book_id, json, now],
        )?;
    }

    for record in state.highlights.values() {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_highlights", e))?;
        tx.execute(
            "INSERT INTO sync_highlights (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, now],
        )?;
    }

    for record in state.bookmarks.values() {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_bookmarks", e))?;
        tx.execute(
            "INSERT INTO sync_bookmarks (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, now],
        )?;
    }

    for record in state.vocab_words.values() {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_vocab_words", e))?;
        tx.execute(
            "INSERT INTO sync_vocab_words (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, now],
        )?;
    }

    for record in state.collections.values() {
        let json =
            serde_json::to_string(record).map_err(|e| to_app_err("encode sync_collections", e))?;
        tx.execute(
            "INSERT INTO sync_collections (id, record_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, json, now],
        )?;
    }

    for books_map in state.collection_memberships.values() {
        for record in books_map.values() {
            let json = serde_json::to_string(record)
                .map_err(|e| to_app_err("encode sync_collection_memberships", e))?;
            tx.execute(
                "INSERT INTO sync_collection_memberships (collection_id, book_id, record_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(collection_id, book_id) DO UPDATE SET
                   record_json = excluded.record_json,
                   updated_at = excluded.updated_at",
                params![record.collection_id, record.book_id, json, now],
            )?;
        }
    }

    for record in state.chats.values() {
        let json = serde_json::to_string(record).map_err(|e| to_app_err("encode sync_chats", e))?;
        tx.execute(
            "INSERT INTO sync_chats (id, book_id, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.book_id, json, now],
        )?;
    }

    for record in state.chat_messages.values() {
        let msg_order = i64::try_from(record.order)
            .map_err(|_| AppError::Other(MergeError::InvalidMessageOrder(0).to_string()))?;
        let json = serde_json::to_string(record)
            .map_err(|e| to_app_err("encode sync_chat_messages", e))?;
        tx.execute(
            "INSERT INTO sync_chat_messages (id, chat_id, msg_order, record_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               chat_id = excluded.chat_id,
               msg_order = excluded.msg_order,
               record_json = excluded.record_json,
               updated_at = excluded.updated_at",
            params![record.id, record.chat_id, msg_order, json, now],
        )?;
    }

    Ok(())
}

/// Reconstruct the normalized `sync::merge::ReplicaState` from the incremental
/// SQLite history tables under a single deferred read transaction so concurrent
/// commits on other connections can never produce a torn snapshot across domains.
pub fn load_replica_state(db: &Db) -> AppResult<ReplicaState> {
    let mut conn = db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let state = load_replica_state_on(&tx)?;
    tx.commit()?;
    Ok(state)
}

/// List all unpublished dirty revisions ordered by `revision_seq ASC` inside an
/// existing read or write transaction.
pub(crate) fn list_dirty_revisions_on(tx: &Transaction<'_>) -> AppResult<Vec<DirtyRevision>> {
    ensure_sync_schema_ready_on(tx)?;
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT domain, entity_id, secondary_id, field, writer_id, counter, revision_seq,
                    base_supersedes_json, unpublished_review_delta, updated_at
             FROM sync_dirty_revisions
             ORDER BY revision_seq ASC, domain ASC, entity_id ASC, secondary_id ASC, field ASC",
        )?;
        let mapped = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        mapped
    };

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
        updated_at,
    ) in rows
    {
        out.push(DirtyRevision {
            domain: parse_domain(&domain_raw)?,
            entity_id,
            secondary_id,
            field,
            writer_id: WriterId::parse(&writer_raw).map_err(|e| to_app_err("dirty writer", e))?,
            counter: u64::try_from(counter)
                .map_err(|_| AppError::Other("negative dirty counter".into()))?,
            revision_seq: u64::try_from(revision_seq)
                .map_err(|_| AppError::Other("negative dirty revision_seq".into()))?,
            base_supersedes: serde_json::from_str(&base_json)
                .map_err(|e| to_app_err("dirty base_supersedes", e))?,
            unpublished_review_delta: u64::try_from(review_delta)
                .map_err(|_| AppError::Other("negative dirty review delta".into()))?,
            updated_at,
        });
    }
    Ok(out)
}

/// List all unpublished dirty revisions ordered by `revision_seq ASC`.
pub fn list_dirty_revisions(db: &Db) -> AppResult<Vec<DirtyRevision>> {
    let mut conn = db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let out = list_dirty_revisions_on(&tx)?;
    tx.commit()?;
    Ok(out)
}

/// Test-only helper simulating confirmation of a clean baseline snapshot up to
/// and including `max_revision_seq`. Rejects confirmation when newer dirty
/// revisions exist after `max_revision_seq` (exact in-flight post-snapshot
/// confirmation belongs to M3b).
#[cfg(test)]
pub(crate) fn mark_revisions_published_up_to(db: &Db, max_revision_seq: u64) -> AppResult<usize> {
    let max_seq = i64::try_from(max_revision_seq)
        .map_err(|_| AppError::Other("max_revision_seq exceeds i64::MAX".into()))?;
    with_synced_tx(db, |tx, _ctx| {
        let newer_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sync_dirty_revisions WHERE revision_seq > ?1",
            params![max_seq],
            |r| r.get(0),
        )?;
        if newer_count > 0 {
            return Err(AppError::Other(format!(
                "cannot confirm revisions up to {max_revision_seq} while {newer_count} newer dirty revision(s) exist"
            )));
        }
        let deleted = tx.execute(
            "DELETE FROM sync_dirty_revisions WHERE revision_seq <= ?1",
            params![max_seq],
        )?;
        Ok(deleted)
    })
}

/// Return the set of distinct `SyncDomain`s currently carrying dirty revisions.
pub fn dirty_domains(db: &Db) -> AppResult<BTreeSet<SyncDomain>> {
    let dirty = list_dirty_revisions(db)?;
    Ok(dirty.into_iter().map(|d| d.domain).collect())
}

// -----------------------------------------------------------------------------
// Explicit Keep & Conflict Resolution (reusing M2b causal rules in SQLite)
// -----------------------------------------------------------------------------

impl SyncTxContext {
    /// Explicitly Keep a book that survived a concurrent deletion, superseding
    /// only `shown_deletions` so unseen concurrent deletions are preserved and
    /// later removing the surviving descendant cannot hide the book.
    pub fn record_keep_book(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_book(tx, book_id)? else {
            return Err(AppError::Other(format!("Book not found in sync_books: {book_id}")));
        };
        let author = self.peek_next_author()?;
        let cand = author_keep(&mut record.lifecycle, "book", book_id, author, shown_deletions)
            .map_err(|e| to_app_err("record_keep_book", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_book(tx, &record, false)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Books,
            book_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_keep_highlight(
        &mut self,
        tx: &Transaction<'_>,
        highlight_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_highlight(tx, highlight_id)? else {
            return Err(AppError::Other(format!(
                "Highlight not found in sync_highlights: {highlight_id}"
            )));
        };
        let author = self.peek_next_author()?;
        let cand = author_keep(
            &mut record.lifecycle,
            "highlight",
            highlight_id,
            author,
            shown_deletions,
        )
        .map_err(|e| to_app_err("record_keep_highlight", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_highlight(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            highlight_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_keep_bookmark(
        &mut self,
        tx: &Transaction<'_>,
        bookmark_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_bookmark(tx, bookmark_id)? else {
            return Err(AppError::Other(format!(
                "Bookmark not found in sync_bookmarks: {bookmark_id}"
            )));
        };
        let author = self.peek_next_author()?;
        let cand = author_keep(
            &mut record.lifecycle,
            "bookmark",
            bookmark_id,
            author,
            shown_deletions,
        )
        .map_err(|e| to_app_err("record_keep_bookmark", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_bookmark(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Bookmarks,
            bookmark_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_keep_vocab_word(
        &mut self,
        tx: &Transaction<'_>,
        vocab_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_vocab(tx, vocab_id)? else {
            return Err(AppError::Other(format!(
                "Vocab word not found in sync_vocab_words: {vocab_id}"
            )));
        };
        let author = self.peek_next_author()?;
        let cand = author_keep(
            &mut record.lifecycle,
            "vocab_word",
            vocab_id,
            author,
            shown_deletions,
        )
        .map_err(|e| to_app_err("record_keep_vocab_word", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_vocab(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::VocabWords,
            vocab_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_keep_collection(
        &mut self,
        tx: &Transaction<'_>,
        collection_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_collection(tx, collection_id)? else {
            return Err(AppError::Other(format!(
                "Collection not found in sync_collections: {collection_id}"
            )));
        };
        let author = self.peek_next_author()?;
        let cand = author_keep(
            &mut record.lifecycle,
            "collection",
            collection_id,
            author,
            shown_deletions,
        )
        .map_err(|e| to_app_err("record_keep_collection", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_collection(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Collections,
            collection_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    pub fn record_keep_chat(
        &mut self,
        tx: &Transaction<'_>,
        chat_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let Some(mut record) = Self::load_chat(tx, chat_id)? else {
            return Err(AppError::Other(format!(
                "Chat not found in sync_chats: {chat_id}"
            )));
        };
        let author = self.peek_next_author()?;
        let cand = author_keep(&mut record.lifecycle, "chat", chat_id, author, shown_deletions)
            .map_err(|e| to_app_err("record_keep_chat", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_chat(tx, &record)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Chats,
            chat_id,
            "",
            "lifecycle",
            cand.author,
            &cand.supersedes,
        )?;
        Ok(true)
    }

    /// Resolve a multi-value reading position conflict following M2's exact
    /// liveness, effective-basis, empty-basis, and no-op rules: supersedes ONLY
    /// `shown_authors` (plus already-covered deleted competitors), never
    /// resurrects a deleted/suppressed book, leaves counters unchanged on
    /// rejection or no-op, and projects the actual M2 winner to `books`.
    pub fn record_resolve_reading_position(
        &mut self,
        tx: &Transaction<'_>,
        book_id: &str,
        chosen: ReadingPosition,
        shown_authors: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        chosen
            .validate()
            .map_err(|e| to_app_err("resolve reading position", e))?;
        let state = load_replica_state_on(tx)?;
        let Some(book) = state.books.get(book_id) else {
            return Err(to_app_err(
                "record_resolve_reading_position",
                MergeError::MissingEntity {
                    kind: "book",
                    id: book_id.to_string(),
                },
            ));
        };
        let projection = state.project();
        if !projection.books.contains_key(book_id) {
            return Err(to_app_err(
                "record_resolve_reading_position",
                MergeError::EntityDeleted {
                    kind: "book",
                    id: book_id.to_string(),
                },
            ));
        }
        let Some(mut rs) = state.reading_states.get(book_id).cloned() else {
            return Err(to_app_err(
                "record_resolve_reading_position",
                MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                },
            ));
        };

        let covered = carried_coverage(&book.lifecycle).remove("reading_state");
        let (should_emit, basis) = {
            let effective = rs.position.effective_register(covered.as_ref());
            let eff_candidates = effective.candidates();
            if !eff_candidates.is_empty() && shown_authors.is_empty() {
                return Err(to_app_err(
                    "record_resolve_reading_position",
                    MergeError::EmptyResolutionBasis {
                        entity_id: book_id.to_string(),
                        field: "reading_state",
                    },
                ));
            }
            for pair in shown_authors {
                if !eff_candidates.iter().any(|c| c.author == *pair) {
                    return Err(to_app_err(
                        "record_resolve_reading_position",
                        MergeError::MissingBaseCandidate {
                            entity_id: book_id.to_string(),
                            author: *pair,
                        },
                    ));
                }
            }
            let emit = !(eff_candidates.len() == 1
                && shown_authors
                    .iter()
                    .all(|pair| *pair == eff_candidates[0].author)
                && eff_candidates[0].value == chosen);
            let mut basis: Vec<AuthoringPair> = shown_authors.to_vec();
            for c in rs.position.candidates() {
                if !eff_candidates.iter().any(|ec| ec.author == c.author)
                    && !basis.contains(&c.author)
                {
                    basis.push(c.author);
                }
            }
            (emit, basis)
        };

        if !should_emit {
            return Ok(false);
        }

        let author = self.peek_next_author()?;
        let cand = rs
            .position
            .author_based_on(book_id, author, chosen, &basis)
            .map_err(|e| to_app_err("record_resolve_reading_position", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_reading_state(tx, &rs)?;
        self.record_dirty_field(
            tx,
            SyncDomain::ReadingStates,
            book_id,
            "",
            "position",
            cand.author,
            &cand.supersedes,
        )?;

        // Project the ACTUAL M2 winner (an unseen concurrent variant may still
        // outrank `chosen`!).
        let projected = rs.project_with_coverage(covered.as_ref());
        let (status, progress, locator) = projected
            .projected
            .as_ref()
            .map(|p| (p.status.as_str(), i32::from(p.progress), p.locator.as_deref()))
            .unwrap_or(("unread", 0, None));
        tx.execute(
            "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
            params![status, progress, locator, self.now, book_id],
        )?;
        Ok(true)
    }

    /// Resolve competing highlight note texts following M2's exact liveness,
    /// effective-basis, empty-basis, and no-op rules: supersedes ONLY
    /// `shown_authors` (plus already-covered deleted competitors), never
    /// resurrects a deleted highlight or suppressed parent book, leaves
    /// counters unchanged on rejection or no-op, and projects the actual M2
    /// winner to `highlights`.
    pub fn record_resolve_highlight_note(
        &mut self,
        tx: &Transaction<'_>,
        highlight_id: &str,
        chosen_note: Option<String>,
        shown_authors: &[AuthoringPair],
    ) -> AppResult<bool> {
        if !self.is_recording() {
            return Ok(false);
        }
        let state = load_replica_state_on(tx)?;
        if !state.highlights.contains_key(highlight_id) {
            return Err(to_app_err(
                "record_resolve_highlight_note",
                MergeError::MissingEntity {
                    kind: "highlight",
                    id: highlight_id.to_string(),
                },
            ));
        }
        let projection = state.project();
        if !projection.highlights.contains_key(highlight_id) {
            return Err(to_app_err(
                "record_resolve_highlight_note",
                MergeError::EntityDeleted {
                    kind: "highlight",
                    id: highlight_id.to_string(),
                },
            ));
        }
        let mut hl = state.highlights[highlight_id].clone();
        let covered = carried_coverage(&hl.lifecycle);
        let (should_emit, basis) = {
            let effective = hl.note.effective_register(covered.get("note"));
            let eff_candidates = effective.candidates();
            if !eff_candidates.is_empty() && shown_authors.is_empty() {
                return Err(to_app_err(
                    "record_resolve_highlight_note",
                    MergeError::EmptyResolutionBasis {
                        entity_id: highlight_id.to_string(),
                        field: "highlight.note",
                    },
                ));
            }
            for pair in shown_authors {
                if !eff_candidates.iter().any(|c| c.author == *pair) {
                    return Err(to_app_err(
                        "record_resolve_highlight_note",
                        MergeError::MissingBaseCandidate {
                            entity_id: highlight_id.to_string(),
                            author: *pair,
                        },
                    ));
                }
            }
            let emit = !(eff_candidates.len() == 1
                && shown_authors
                    .iter()
                    .all(|pair| *pair == eff_candidates[0].author)
                && eff_candidates[0].value == chosen_note);
            let mut basis: Vec<AuthoringPair> = shown_authors.to_vec();
            for c in hl.note.candidates() {
                if !eff_candidates.iter().any(|ec| ec.author == c.author)
                    && !basis.contains(&c.author)
                {
                    basis.push(c.author);
                }
            }
            (emit, basis)
        };

        if !should_emit {
            return Ok(false);
        }

        let author = self.peek_next_author()?;
        let cand = hl
            .note
            .author_based_on(highlight_id, author, chosen_note, &basis)
            .map_err(|e| to_app_err("record_resolve_highlight_note", e))?;
        self.state.counter = author.counter;
        self.state_dirty = true;
        self.save_highlight(tx, &hl)?;
        self.record_dirty_field(
            tx,
            SyncDomain::Highlights,
            highlight_id,
            "",
            "note",
            cand.author,
            &cand.supersedes,
        )?;

        // Project the ACTUAL M2 winner (an unseen concurrent variant may still
        // outrank `chosen_note`!).
        let projected = hl.project();
        tx.execute(
            "UPDATE highlights SET note = ?1, updated_at = ?2 WHERE id = ?3",
            params![projected.note, self.now, highlight_id],
        )?;
        Ok(true)
    }
}

/// Atomically persist an explicit `Keep` choice on a book that survived deletion.
pub fn keep_book(db: &Db, book_id: &str, shown_deletions: &[AuthoringPair]) -> AppResult<bool> {
    with_synced_tx(db, |tx, ctx| ctx.record_keep_book(tx, book_id, shown_deletions))
}

/// Atomically persist an explicit `Keep` choice on a highlight that survived deletion.
pub fn keep_highlight(
    db: &Db,
    highlight_id: &str,
    shown_deletions: &[AuthoringPair],
) -> AppResult<bool> {
    with_synced_tx(db, |tx, ctx| {
        ctx.record_keep_highlight(tx, highlight_id, shown_deletions)
    })
}

/// Atomically resolve a divergent reading position conflict in SQLite.
pub fn resolve_reading_position(
    db: &Db,
    book_id: &str,
    chosen: ReadingPosition,
    shown_authors: &[AuthoringPair],
) -> AppResult<bool> {
    with_synced_tx(db, |tx, ctx| {
        ctx.record_resolve_reading_position(tx, book_id, chosen.clone(), shown_authors)
    })
}

/// Atomically resolve competing highlight note texts in SQLite.
pub fn resolve_highlight_note(
    db: &Db,
    highlight_id: &str,
    chosen_note: Option<String>,
    shown_authors: &[AuthoringPair],
) -> AppResult<bool> {
    with_synced_tx(db, |tx, ctx| {
        ctx.record_resolve_highlight_note(tx, highlight_id, chosen_note.clone(), shown_authors)
    })
}
