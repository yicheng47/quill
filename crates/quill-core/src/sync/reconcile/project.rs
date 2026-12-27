//! Deterministic SQLite visible-table projection and local asset/row integrity
//! inspection (#370 M3c).
//!
//! Projects a merged `ReplicaState` / `ReplicaProjection` directly into Quill's
//! visible SQLite tables (`books`, `highlights`, `bookmarks`, `vocab_words`,
//! `collections`, `collection_books`, `chats`, `chat_messages`) inside an
//! existing `BEGIN IMMEDIATE` transaction without allocating writer counters,
//! touching `sync_dirty_revisions`, wiping local-only columns (`pages`,
//! `settings`, `translations`, existing safe `file_path`s, verified
//! `cover_data`), or resurrecting deleted entities.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::db::Db;
use crate::sync::format::{check_blob_payload_allowed, LibraryId, ObjectKey, Sha256Digest};
use crate::sync::merge::{BookFormat, ContentRef, ReplicaProjection, ReplicaState};
use crate::sync::publish::verify_blob_file_streaming;

use super::{AssetKind, ReconcileError, ReconcileResult};

/// Entity and asset IDs mutated by metadata receive, binary installation, or
/// local repair so callers and future UI hooks can refresh only affected items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AffectedIds {
    pub book_ids: BTreeSet<String>,
    pub highlight_ids: BTreeSet<String>,
    pub bookmark_ids: BTreeSet<String>,
    pub vocab_ids: BTreeSet<String>,
    pub collection_ids: BTreeSet<String>,
    pub chat_ids: BTreeSet<String>,
    pub cover_book_ids: BTreeSet<String>,
    pub book_file_ids: BTreeSet<String>,
}

impl AffectedIds {
    pub fn is_empty(&self) -> bool {
        self.book_ids.is_empty()
            && self.highlight_ids.is_empty()
            && self.bookmark_ids.is_empty()
            && self.vocab_ids.is_empty()
            && self.collection_ids.is_empty()
            && self.chat_ids.is_empty()
            && self.cover_book_ids.is_empty()
            && self.book_file_ids.is_empty()
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.book_ids.extend(other.book_ids.iter().cloned());
        self.highlight_ids
            .extend(other.highlight_ids.iter().cloned());
        self.bookmark_ids.extend(other.bookmark_ids.iter().cloned());
        self.vocab_ids.extend(other.vocab_ids.iter().cloned());
        self.collection_ids
            .extend(other.collection_ids.iter().cloned());
        self.chat_ids.extend(other.chat_ids.iter().cloned());
        self.cover_book_ids
            .extend(other.cover_book_ids.iter().cloned());
        self.book_file_ids
            .extend(other.book_file_ids.iter().cloned());
    }
}

/// Canonical case-insensitive path key for detecting book file collisions on
/// both case-sensitive and case-insensitive (macOS APFS / Windows NTFS) disks.
pub(crate) fn canonical_rel_path_key(rel: &str) -> String {
    rel.replace('\\', "/").to_lowercase()
}

/// Deterministic safe relative path under `books/` for a synced book whose
/// local row does not already carry a safe `books/<name>` path.
pub(crate) fn default_book_rel_path(book_id: &str, format: BookFormat) -> String {
    let candidate = format!("books/{book_id}.{}", format.as_str());
    if is_safe_book_rel_path(&candidate) {
        candidate
    } else {
        let hash = Sha256Digest::from_bytes(book_id.as_bytes());
        format!("books/book-{}.{}", &hash.hex()[..16], format.as_str())
    }
}

/// Allocate a safe relative path directly inside `books/` guaranteed not to
/// collide (even case-insensitively) with any path in `occupied_canonical` or
/// (when `data_dir` is supplied and a collision forced disambiguation) any
/// pre-existing file on disk.
pub(crate) fn allocate_distinct_book_rel_path(
    book_id: &str,
    format: BookFormat,
    occupied_canonical: &BTreeSet<String>,
    data_dir: Option<&Path>,
) -> String {
    let base = default_book_rel_path(book_id, format);
    if !occupied_canonical.contains(&canonical_rel_path_key(&base)) {
        return base;
    }

    let hash = Sha256Digest::from_bytes(book_id.as_bytes());
    let short = &hash.hex()[..12];
    let safe_stem: String = book_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    let stem = if safe_stem.is_empty() {
        "book"
    } else {
        safe_stem.as_str()
    };

    for suffix in 0u32.. {
        let candidate = if suffix == 0 {
            format!("books/{stem}-{short}.{}", format.as_str())
        } else {
            format!("books/{stem}-{short}-{suffix}.{}", format.as_str())
        };
        let canon = canonical_rel_path_key(&candidate);
        if occupied_canonical.contains(&canon) {
            continue;
        }
        if let Some(dir) = data_dir {
            if dir.join(&candidate).exists() {
                continue;
            }
        }
        return candidate;
    }
    unreachable!("unbounded u32 suffix loop")
}

/// Return true iff `rel` is a strict relative path directly inside `books/`
/// with no traversal segments or subdirectories.
pub(crate) fn is_safe_book_rel_path(rel: &str) -> bool {
    let Some(name) = rel.strip_prefix("books/") else {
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

#[derive(Debug, Clone, Default)]
pub(crate) struct ProjectionApplyResult {
    pub affected: AffectedIds,
    pub deleted_book_files: Vec<String>,
}

/// Apply `projection` (derived from `state`) to all visible library tables
/// inside an active `BEGIN IMMEDIATE` transaction.
///
/// Safety guarantees:
/// - Never writes to `sync_dirty_revisions` or `sync_local_state`.
/// - Only removes visible rows whose entity ID is explicitly tracked in `state`
///   and absent from `projection` (suppressed by deletion or withheld as an
///   unresolved child). Uncaptured local rows are never deleted.
/// - Preserves local-only columns (`books.pages`, existing safe
///   `books.file_path`, existing `books.cover_data`, `settings`, `translations`).
/// - Skips no-op updates so unchanged rows keep their existing `updated_at` and
///   do not inflate `affected`.
pub(crate) fn apply_projection_in_tx(
    tx: &Transaction<'_>,
    state: &ReplicaState,
    projection: &ReplicaProjection,
    now: i64,
) -> ReconcileResult<ProjectionApplyResult> {
    let mut out = ProjectionApplyResult::default();

    // -------------------------------------------------------------------------
    // 1. Books (+ reading state columns)
    // -------------------------------------------------------------------------
    let mut occupied_book_paths: BTreeSet<String> = {
        let mut stmt = tx.prepare("SELECT file_path FROM books")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(|p| canonical_rel_path_key(&p)).collect()
    };

    for (book_id, bp) in &projection.books {
        let title = bp.title.as_deref().unwrap_or("");
        let author = bp.author.as_deref().unwrap_or("");
        let format = bp.format.as_str();
        let (status, progress, current_cfi) = projection
            .reading_states
            .get(book_id)
            .and_then(|rs| rs.projected.as_ref())
            .map(|pos| {
                (
                    pos.status.as_str(),
                    i32::from(pos.progress),
                    pos.locator.as_deref(),
                )
            })
            .unwrap_or(("unread", 0, None));

        type ExistingBookCols = (
            String,
            String,
            Option<String>,
            String,
            String,
            Option<String>,
            String,
            i32,
            Option<String>,
            i64,
        );
        let existing: Option<ExistingBookCols> = tx
            .query_row(
                "SELECT title, author, description, file_path, format, genre,
                        status, progress, current_cfi, created_at
                 FROM books WHERE id = ?1",
                params![book_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                },
            )
            .optional()?;

        match existing {
            Some((
                cur_title,
                cur_author,
                cur_desc,
                cur_file_path,
                cur_format,
                cur_genre,
                cur_status,
                cur_progress,
                cur_cfi,
                cur_created_at,
            )) => {
                let target_file_path = if is_safe_book_rel_path(&cur_file_path) {
                    cur_file_path.clone()
                } else {
                    let allocated = allocate_distinct_book_rel_path(
                        book_id,
                        bp.format,
                        &occupied_book_paths,
                        None,
                    );
                    occupied_book_paths.insert(canonical_rel_path_key(&allocated));
                    allocated
                };
                let changed = cur_title != title
                    || cur_author != author
                    || cur_desc != bp.description
                    || cur_file_path != target_file_path
                    || cur_format != format
                    || cur_genre != bp.genre
                    || cur_status != status
                    || cur_progress != progress
                    || cur_cfi.as_deref() != current_cfi
                    || cur_created_at != bp.created_at;
                if changed {
                    tx.execute(
                        "UPDATE books
                         SET title = ?1, author = ?2, description = ?3, file_path = ?4,
                             format = ?5, genre = ?6, status = ?7, progress = ?8,
                             current_cfi = ?9, created_at = ?10, updated_at = ?11
                         WHERE id = ?12",
                        params![
                            title,
                            author,
                            bp.description,
                            target_file_path,
                            format,
                            bp.genre,
                            status,
                            progress,
                            current_cfi,
                            bp.created_at,
                            now,
                            book_id,
                        ],
                    )?;
                    out.affected.book_ids.insert(book_id.clone());
                }
            }
            None => {
                let rel_file_path = allocate_distinct_book_rel_path(
                    book_id,
                    bp.format,
                    &occupied_book_paths,
                    None,
                );
                occupied_book_paths.insert(canonical_rel_path_key(&rel_file_path));
                tx.execute(
                    "INSERT INTO books
                       (id, title, author, description, cover_path, file_path, format, genre,
                        pages, status, progress, current_cfi, created_at, updated_at, cover_data)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11, ?12, NULL)",
                    params![
                        book_id,
                        title,
                        author,
                        bp.description,
                        rel_file_path,
                        format,
                        bp.genre,
                        status,
                        progress,
                        current_cfi,
                        bp.created_at,
                        now,
                    ],
                )?;
                out.affected.book_ids.insert(book_id.clone());
            }
        }
    }

    for book_id in state.books.keys() {
        if projection.books.contains_key(book_id) {
            continue;
        }
        let existing_file: Option<String> = tx
            .query_row(
                "SELECT file_path FROM books WHERE id = ?1",
                params![book_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(file_path) = existing_file {
            // Collect affected child and surviving collection IDs BEFORE
            // cascading deletes so callers refresh every removed child and
            // surviving collection membership cleanly.
            {
                let mut stmt = tx.prepare("SELECT id FROM chats WHERE book_id = ?1")?;
                let ids = stmt
                    .query_map(params![book_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out.affected.chat_ids.extend(ids);
            }
            {
                let mut stmt =
                    tx.prepare("SELECT collection_id FROM collection_books WHERE book_id = ?1")?;
                let ids = stmt
                    .query_map(params![book_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out.affected.collection_ids.extend(ids);
            }
            {
                let mut stmt = tx.prepare("SELECT id FROM highlights WHERE book_id = ?1")?;
                let ids = stmt
                    .query_map(params![book_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out.affected.highlight_ids.extend(ids);
            }
            {
                let mut stmt = tx.prepare("SELECT id FROM bookmarks WHERE book_id = ?1")?;
                let ids = stmt
                    .query_map(params![book_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out.affected.bookmark_ids.extend(ids);
            }
            {
                let mut stmt = tx.prepare("SELECT id FROM vocab_words WHERE book_id = ?1")?;
                let ids = stmt
                    .query_map(params![book_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                out.affected.vocab_ids.extend(ids);
            }

            tx.execute(
                "DELETE FROM chat_messages WHERE chat_id IN (SELECT id FROM chats WHERE book_id = ?1)",
                params![book_id],
            )?;
            tx.execute("DELETE FROM chats WHERE book_id = ?1", params![book_id])?;
            tx.execute(
                "DELETE FROM collection_books WHERE book_id = ?1",
                params![book_id],
            )?;
            tx.execute(
                "DELETE FROM highlights WHERE book_id = ?1",
                params![book_id],
            )?;
            tx.execute("DELETE FROM bookmarks WHERE book_id = ?1", params![book_id])?;
            tx.execute(
                "DELETE FROM vocab_words WHERE book_id = ?1",
                params![book_id],
            )?;
            tx.execute(
                "DELETE FROM book_settings WHERE book_id = ?1",
                params![book_id],
            )?;
            tx.execute("DELETE FROM books WHERE id = ?1", params![book_id])?;
            if is_safe_book_rel_path(&file_path) {
                out.deleted_book_files.push(file_path);
            }
            out.affected.book_ids.insert(book_id.clone());
        }
    }

    // -------------------------------------------------------------------------
    // 2. Highlights
    // -------------------------------------------------------------------------
    for (hl_id, hp) in &projection.highlights {
        let rec = &state.highlights[hl_id];
        let color = hp.color.as_deref().unwrap_or("yellow");
        let note = hp.note.as_deref();

        type ExistingHighlightCols = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
        );
        let existing: Option<ExistingHighlightCols> = tx
            .query_row(
                "SELECT book_id, cfi_range, color, note, text_content, created_at
                 FROM highlights WHERE id = ?1",
                params![hl_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;

        match existing {
            Some((cur_bid, cur_cfi, cur_color, cur_note, cur_text, cur_created)) => {
                // Preserve existing `created_at` when synced `rec.created_at` is
                // NULL so idle passes do not rewrite unchanged highlight rows.
                let target_created = rec.created_at.unwrap_or(cur_created);
                if cur_bid != rec.book_id
                    || cur_cfi != rec.cfi_range
                    || cur_color != color
                    || cur_note.as_deref() != note
                    || cur_text != rec.text_content
                    || cur_created != target_created
                {
                    tx.execute(
                        "UPDATE highlights
                         SET book_id = ?1, cfi_range = ?2, color = ?3, note = ?4,
                             text_content = ?5, created_at = ?6, updated_at = ?7
                         WHERE id = ?8",
                        params![
                            rec.book_id,
                            rec.cfi_range,
                            color,
                            note,
                            rec.text_content,
                            target_created,
                            now,
                            hl_id,
                        ],
                    )?;
                    out.affected.highlight_ids.insert(hl_id.clone());
                    out.affected.book_ids.insert(rec.book_id.clone());
                }
            }
            None => {
                let created_at = rec.created_at.unwrap_or(now);
                tx.execute(
                    "INSERT INTO highlights
                       (id, book_id, cfi_range, color, note, text_content, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        hl_id,
                        rec.book_id,
                        rec.cfi_range,
                        color,
                        note,
                        rec.text_content,
                        created_at,
                        now,
                    ],
                )?;
                out.affected.highlight_ids.insert(hl_id.clone());
                out.affected.book_ids.insert(rec.book_id.clone());
            }
        }
    }

    for (hl_id, rec) in &state.highlights {
        if projection.highlights.contains_key(hl_id) {
            continue;
        }
        let deleted = tx.execute("DELETE FROM highlights WHERE id = ?1", params![hl_id])?;
        if deleted > 0 {
            out.affected.highlight_ids.insert(hl_id.clone());
            out.affected.book_ids.insert(rec.book_id.clone());
        }
    }

    // -------------------------------------------------------------------------
    // 3. Bookmarks
    // -------------------------------------------------------------------------
    for (bm_id, bp) in &projection.bookmarks {
        let existing: Option<(String, String, Option<String>, i64)> = tx
            .query_row(
                "SELECT book_id, cfi, label, created_at FROM bookmarks WHERE id = ?1",
                params![bm_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        match existing {
            Some((cur_bid, cur_cfi, cur_label, cur_created)) => {
                if cur_bid != bp.book_id
                    || cur_cfi != bp.cfi
                    || cur_label != bp.label
                    || cur_created != bp.created_at
                {
                    tx.execute(
                        "UPDATE bookmarks
                         SET book_id = ?1, cfi = ?2, label = ?3, created_at = ?4, updated_at = ?5
                         WHERE id = ?6",
                        params![bp.book_id, bp.cfi, bp.label, bp.created_at, now, bm_id],
                    )?;
                    out.affected.bookmark_ids.insert(bm_id.clone());
                    out.affected.book_ids.insert(bp.book_id.clone());
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO bookmarks (id, book_id, cfi, label, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![bm_id, bp.book_id, bp.cfi, bp.label, bp.created_at, now],
                )?;
                out.affected.bookmark_ids.insert(bm_id.clone());
                out.affected.book_ids.insert(bp.book_id.clone());
            }
        }
    }

    for (bm_id, rec) in &state.bookmarks {
        if projection.bookmarks.contains_key(bm_id) {
            continue;
        }
        let deleted = tx.execute("DELETE FROM bookmarks WHERE id = ?1", params![bm_id])?;
        if deleted > 0 {
            out.affected.bookmark_ids.insert(bm_id.clone());
            out.affected.book_ids.insert(rec.book_id.clone());
        }
    }

    // -------------------------------------------------------------------------
    // 4. Vocabulary words
    // -------------------------------------------------------------------------
    for (vw_id, vp) in &projection.vocab_words {
        let review_count = i64::try_from(vp.review_count).map_err(|_| {
            ReconcileError::CorruptState(format!("vocab review_count overflow for {vw_id}"))
        })?;
        let mastery = vp.mastery.as_str();

        type ExistingVocabCols = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            i64,
            Option<i64>,
            i64,
        );
        let existing: Option<ExistingVocabCols> = tx
            .query_row(
                "SELECT book_id, word, definition, context_sentence, context_explanation,
                        cfi, mastery, review_count, next_review_at, created_at
                 FROM vocab_words WHERE id = ?1",
                params![vw_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                },
            )
            .optional()?;

        match existing {
            Some((
                cur_bid,
                cur_word,
                cur_def,
                cur_ctx,
                cur_expl,
                cur_cfi,
                cur_mastery,
                cur_reviews,
                cur_next_rev,
                cur_created,
            )) => {
                if cur_bid != vp.book_id
                    || cur_word != vp.word
                    || cur_def != vp.definition
                    || cur_ctx != vp.context_sentence
                    || cur_expl != vp.context_explanation
                    || cur_cfi != vp.cfi
                    || cur_mastery != mastery
                    || cur_reviews != review_count
                    || cur_next_rev != vp.next_review_at
                    || cur_created != vp.created_at
                {
                    tx.execute(
                        "UPDATE vocab_words
                         SET book_id = ?1, word = ?2, definition = ?3, context_sentence = ?4,
                             context_explanation = ?5, cfi = ?6, mastery = ?7, review_count = ?8,
                             next_review_at = ?9, created_at = ?10, updated_at = ?11
                         WHERE id = ?12",
                        params![
                            vp.book_id,
                            vp.word,
                            vp.definition,
                            vp.context_sentence,
                            vp.context_explanation,
                            vp.cfi,
                            mastery,
                            review_count,
                            vp.next_review_at,
                            vp.created_at,
                            now,
                            vw_id,
                        ],
                    )?;
                    out.affected.vocab_ids.insert(vw_id.clone());
                    out.affected.book_ids.insert(vp.book_id.clone());
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO vocab_words
                       (id, book_id, word, definition, context_sentence, context_explanation,
                        cfi, mastery, review_count, next_review_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        vw_id,
                        vp.book_id,
                        vp.word,
                        vp.definition,
                        vp.context_sentence,
                        vp.context_explanation,
                        vp.cfi,
                        mastery,
                        review_count,
                        vp.next_review_at,
                        vp.created_at,
                        now,
                    ],
                )?;
                out.affected.vocab_ids.insert(vw_id.clone());
                out.affected.book_ids.insert(vp.book_id.clone());
            }
        }
    }

    for (vw_id, rec) in &state.vocab_words {
        if projection.vocab_words.contains_key(vw_id) {
            continue;
        }
        let deleted = tx.execute("DELETE FROM vocab_words WHERE id = ?1", params![vw_id])?;
        if deleted > 0 {
            out.affected.vocab_ids.insert(vw_id.clone());
            out.affected.book_ids.insert(rec.book_id.clone());
        }
    }

    // -------------------------------------------------------------------------
    // 5. Collections & Memberships
    // -------------------------------------------------------------------------
    for (col_id, cp) in &projection.collections {
        let name = cp.name.as_deref().unwrap_or("");
        let existing: Option<(String, i32, i64)> = tx
            .query_row(
                "SELECT name, sort_order, created_at FROM collections WHERE id = ?1",
                params![col_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        match existing {
            Some((cur_name, cur_order, cur_created)) => {
                if cur_name != name || cur_order != cp.sort_order || cur_created != cp.created_at {
                    tx.execute(
                        "UPDATE collections
                         SET name = ?1, sort_order = ?2, created_at = ?3, updated_at = ?4
                         WHERE id = ?5",
                        params![name, cp.sort_order, cp.created_at, now, col_id],
                    )?;
                    out.affected.collection_ids.insert(col_id.clone());
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO collections (id, name, sort_order, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![col_id, name, cp.sort_order, cp.created_at, now],
                )?;
                out.affected.collection_ids.insert(col_id.clone());
            }
        }
    }

    for col_id in state.collections.keys() {
        if projection.collections.contains_key(col_id) {
            continue;
        }
        {
            let mut stmt =
                tx.prepare("SELECT book_id FROM collection_books WHERE collection_id = ?1")?;
            let member_books = stmt
                .query_map(params![col_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out.affected.book_ids.extend(member_books);
        }
        tx.execute(
            "DELETE FROM collection_books WHERE collection_id = ?1",
            params![col_id],
        )?;
        let deleted = tx.execute("DELETE FROM collections WHERE id = ?1", params![col_id])?;
        if deleted > 0 {
            out.affected.collection_ids.insert(col_id.clone());
        }
    }

    let visible_memberships: BTreeSet<(&str, &str)> = projection
        .collection_memberships
        .iter()
        .map(|m| (m.collection_id.as_str(), m.book_id.as_str()))
        .collect();

    for &(cid, bid) in &visible_memberships {
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO collection_books (collection_id, book_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3)",
            params![cid, bid, now],
        )?;
        if inserted > 0 {
            out.affected.collection_ids.insert(cid.to_string());
            out.affected.book_ids.insert(bid.to_string());
        }
    }

    for (cid, books_map) in &state.collection_memberships {
        for bid in books_map.keys() {
            if visible_memberships.contains(&(cid.as_str(), bid.as_str())) {
                continue;
            }
            let deleted = tx.execute(
                "DELETE FROM collection_books WHERE collection_id = ?1 AND book_id = ?2",
                params![cid, bid],
            )?;
            if deleted > 0 {
                out.affected.collection_ids.insert(cid.clone());
                out.affected.book_ids.insert(bid.clone());
            }
        }
    }

    // -------------------------------------------------------------------------
    // 6. Chats & Messages
    // -------------------------------------------------------------------------
    for (chat_id, cp) in &projection.chats {
        let title = cp.title.as_deref().unwrap_or("New chat");
        let pinned = i64::from(cp.pinned);
        type ExistingChatCols = (
            String,
            String,
            Option<String>,
            i64,
            Option<String>,
            i64,
        );
        let existing: Option<ExistingChatCols> = tx
            .query_row(
                "SELECT book_id, title, model, pinned, metadata, created_at
                 FROM chats WHERE id = ?1",
                params![chat_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;

        match existing {
            Some((cur_bid, cur_title, cur_model, cur_pinned, cur_meta, cur_created)) => {
                if cur_bid != cp.book_id
                    || cur_title != title
                    || cur_model != cp.model
                    || cur_pinned != pinned
                    || cur_meta != cp.metadata
                    || cur_created != cp.created_at
                {
                    tx.execute(
                        "UPDATE chats
                         SET book_id = ?1, title = ?2, model = ?3, pinned = ?4,
                             metadata = ?5, created_at = ?6, updated_at = ?7
                         WHERE id = ?8",
                        params![
                            cp.book_id,
                            title,
                            cp.model,
                            pinned,
                            cp.metadata,
                            cp.created_at,
                            now,
                            chat_id,
                        ],
                    )?;
                    out.affected.chat_ids.insert(chat_id.clone());
                    out.affected.book_ids.insert(cp.book_id.clone());
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO chats
                       (id, book_id, title, model, pinned, metadata, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        chat_id,
                        cp.book_id,
                        title,
                        cp.model,
                        pinned,
                        cp.metadata,
                        cp.created_at,
                        now,
                    ],
                )?;
                out.affected.chat_ids.insert(chat_id.clone());
                out.affected.book_ids.insert(cp.book_id.clone());
            }
        }
    }

    for (chat_id, rec) in &state.chats {
        if projection.chats.contains_key(chat_id) {
            continue;
        }
        tx.execute(
            "DELETE FROM chat_messages WHERE chat_id = ?1",
            params![chat_id],
        )?;
        let deleted = tx.execute("DELETE FROM chats WHERE id = ?1", params![chat_id])?;
        if deleted > 0 {
            out.affected.chat_ids.insert(chat_id.clone());
            out.affected.book_ids.insert(rec.book_id.clone());
        }
    }

    let mut ordered_messages: Vec<_> = projection.chat_messages.values().collect();
    ordered_messages.sort_by(|a, b| {
        (a.chat_id.as_str(), a.order, a.id.as_str()).cmp(&(
            b.chat_id.as_str(),
            b.order,
            b.id.as_str(),
        ))
    });

    for mp in ordered_messages {
        type ExistingMsgCols = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
        );
        let existing: Option<ExistingMsgCols> = tx
            .query_row(
                "SELECT chat_id, role, content, context, metadata, created_at
                 FROM chat_messages WHERE id = ?1",
                params![mp.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;

        match existing {
            Some((cur_cid, cur_role, cur_content, cur_ctx, cur_meta, cur_created)) => {
                if cur_cid != mp.chat_id
                    || cur_role != mp.role
                    || cur_content != mp.content
                    || cur_ctx != mp.context
                    || cur_meta != mp.metadata
                    || cur_created != mp.created_at
                {
                    tx.execute(
                        "UPDATE chat_messages
                         SET chat_id = ?1, role = ?2, content = ?3, context = ?4,
                             metadata = ?5, created_at = ?6, updated_at = ?7
                         WHERE id = ?8",
                        params![
                            mp.chat_id,
                            mp.role,
                            mp.content,
                            mp.context,
                            mp.metadata,
                            mp.created_at,
                            now,
                            mp.id,
                        ],
                    )?;
                    out.affected.chat_ids.insert(mp.chat_id.clone());
                    if let Some(chat) = projection.chats.get(&mp.chat_id) {
                        out.affected.book_ids.insert(chat.book_id.clone());
                    }
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO chat_messages
                       (id, chat_id, role, content, context, metadata, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        mp.id,
                        mp.chat_id,
                        mp.role,
                        mp.content,
                        mp.context,
                        mp.metadata,
                        mp.created_at,
                        now,
                    ],
                )?;
                out.affected.chat_ids.insert(mp.chat_id.clone());
                if let Some(chat) = projection.chats.get(&mp.chat_id) {
                    out.affected.book_ids.insert(chat.book_id.clone());
                }
            }
        }
    }

    for (msg_id, rec) in &state.chat_messages {
        if projection.chat_messages.contains_key(msg_id) {
            continue;
        }
        let deleted = tx.execute("DELETE FROM chat_messages WHERE id = ?1", params![msg_id])?;
        if deleted > 0 {
            out.affected.chat_ids.insert(rec.chat_id.clone());
            if let Some(chat) = state.chats.get(&rec.chat_id) {
                out.affected.book_ids.insert(chat.book_id.clone());
            }
        }
    }

    Ok(out)
}

/// Safely unlink local book files belonging to remotely deleted books AFTER
/// commit, failing closed (skipping ALL unlinks) on any query/row error and
/// checking live `books.file_path` references case-insensitively so aliased or
/// shared paths on macOS/Windows can never unlink a surviving book's file.
pub(crate) fn unlink_deleted_book_files_after_commit(db: &Db, deleted_files: &[String]) {
    if deleted_files.is_empty() {
        return;
    }
    let live_canonical_paths: BTreeSet<String> = {
        let conn = db.reader();
        let Ok(mut stmt) = conn.prepare("SELECT file_path FROM books") else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return;
        };
        let mut set = BTreeSet::new();
        for row in rows {
            let Ok(path) = row else {
                // Fail closed on any row read error rather than risking unlinking
                // a surviving book's file.
                return;
            };
            set.insert(canonical_rel_path_key(&path));
        }
        set
    };
    for rel in deleted_files {
        if !is_safe_book_rel_path(rel) {
            continue;
        }
        if live_canonical_paths.contains(&canonical_rel_path_key(rel)) {
            continue;
        }
        let abs = db.resolve_path(rel);
        if fs::symlink_metadata(&abs)
            .ok()
            .is_some_and(|m| m.file_type().is_symlink())
        {
            continue;
        }
        let _ = fs::remove_file(&abs);
    }
}

/// Result of inspecting one live book's local file or cover outside any SQLite
/// write lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingAssetSpec {
    pub book_id: String,
    pub asset_kind: AssetKind,
    pub digest: Sha256Digest,
    pub byte_length: u64,
    pub media_type: String,
    pub object_key: ObjectKey,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LocalAssetInspection {
    /// Assets confirmed locally present with exact matching length, SHA-256,
    /// and non-SQLite header.
    pub valid_assets: BTreeSet<(String, AssetKind)>,
    /// Live book assets missing or damaged locally that must be queued/repaired.
    pub missing_assets: Vec<MissingAssetSpec>,
    /// Live books with `cover_ref == None` whose stale cover queue rows (if any)
    /// should be cleared.
    pub books_without_cover: BTreeSet<String>,
}

/// Verify every live book's local file on disk and `books.cover_data` BLOB
/// OUTSIDE any SQLite write lock (streaming 64 KiB SHA-256 for files).
pub(crate) fn inspect_local_assets(
    db: &Db,
    library_id: &LibraryId,
    projection: &ReplicaProjection,
) -> ReconcileResult<LocalAssetInspection> {
    struct LiveRowSnapshot {
        file_path: Option<String>,
        cover_data: Option<Vec<u8>>,
    }

    let rows: BTreeMap<String, LiveRowSnapshot> = {
        let mut conn = db.reader();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut map = BTreeMap::new();
        let mut stmt = tx.prepare("SELECT id, file_path, cover_data FROM books")?;
        let fetched = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        tx.commit()?;
        for (id, file_path, cover_data) in fetched {
            map.insert(
                id,
                LiveRowSnapshot {
                    file_path: Some(file_path),
                    cover_data,
                },
            );
        }
        map
    };

    let mut path_holders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, row) in &rows {
        if let Some(ref p) = row.file_path {
            if is_safe_book_rel_path(p) {
                path_holders
                    .entry(canonical_rel_path_key(p))
                    .or_default()
                    .push(id.clone());
            }
        }
    }

    let mut report = LocalAssetInspection::default();

    for (book_id, bp) in &projection.books {
        let row = rows.get(book_id);

        // 1. Check book binary file on disk AND exclusive ownership (no
        //    case-insensitive path aliasing with another book row).
        let file_digest = Sha256Digest::parse_canonical(&bp.file_ref.digest)?;
        let file_obj_key = ObjectKey::blob(library_id.clone(), file_digest.clone());
        let (file_rel, row_path_shared) = match row
            .and_then(|r| r.file_path.as_deref())
            .filter(|p| is_safe_book_rel_path(p))
        {
            Some(p) => {
                let canon = canonical_rel_path_key(p);
                let holders = path_holders.get(&canon).map(Vec::as_slice).unwrap_or(&[]);
                let shared_with_other = holders.len() > 1;
                (p.to_string(), shared_with_other)
            }
            None => {
                let def = default_book_rel_path(book_id, bp.format);
                let canon = canonical_rel_path_key(&def);
                let held_by_other = path_holders
                    .get(&canon)
                    .is_some_and(|h| h.iter().any(|other| other != book_id));
                (def, held_by_other)
            }
        };
        let abs_file = db.resolve_path(&file_rel);
        let bytes_match = abs_file.exists()
            && !fs::symlink_metadata(&abs_file)
                .ok()
                .is_some_and(|m| m.file_type().is_symlink())
            && verify_blob_file_streaming(
                &file_obj_key,
                &abs_file,
                &file_digest,
                bp.file_ref.byte_length,
            )
            .is_ok();
        let owns_shared_path = if row_path_shared && bytes_match {
            // If two rows accidentally point to the same path and both match
            // identical bytes, only the canonical owner (matching default path,
            // or lexicographically first ID) retains the existing path while
            // the duplicate row repairs into its own distinct file.
            let canon = canonical_rel_path_key(&file_rel);
            let holders = path_holders.get(&canon).map(Vec::as_slice).unwrap_or(&[]);
            let preferred_owner = holders
                .iter()
                .find(|hid| {
                    projection
                        .books
                        .get(*hid)
                        .is_some_and(|hbp| {
                            canonical_rel_path_key(&default_book_rel_path(hid, hbp.format)) == canon
                        })
                })
                .or_else(|| holders.first());
            preferred_owner == Some(book_id)
        } else {
            !row_path_shared
        };
        let file_valid = bytes_match && owns_shared_path;
        if file_valid {
            report.valid_assets.insert((book_id.clone(), AssetKind::BookFile));
        } else {
            report.missing_assets.push(MissingAssetSpec {
                book_id: book_id.clone(),
                asset_kind: AssetKind::BookFile,
                digest: file_digest,
                byte_length: bp.file_ref.byte_length,
                media_type: bp.file_ref.media_type.clone(),
                object_key: file_obj_key,
            });
        }

        // 2. Check cover BLOB in books.cover_data.
        match &bp.cover_ref {
            Some(cover_ref) => {
                let cover_digest = Sha256Digest::parse_canonical(&cover_ref.digest)?;
                let cover_obj_key = ObjectKey::blob(library_id.clone(), cover_digest.clone());
                let cover_valid = row
                    .and_then(|r| r.cover_data.as_deref())
                    .is_some_and(|bytes| verify_cover_bytes(&cover_obj_key, bytes, cover_ref));
                if cover_valid {
                    report.valid_assets.insert((book_id.clone(), AssetKind::Cover));
                } else {
                    report.missing_assets.push(MissingAssetSpec {
                        book_id: book_id.clone(),
                        asset_kind: AssetKind::Cover,
                        digest: cover_digest,
                        byte_length: cover_ref.byte_length,
                        media_type: cover_ref.media_type.clone(),
                        object_key: cover_obj_key,
                    });
                }
            }
            None => {
                report.books_without_cover.insert(book_id.clone());
            }
        }
    }

    Ok(report)
}

pub(crate) fn verify_cover_bytes(
    object_key: &ObjectKey,
    bytes: &[u8],
    expected: &ContentRef,
) -> bool {
    if bytes.is_empty() || bytes.len() as u64 != expected.byte_length {
        return false;
    }
    let Ok(expected_digest) = Sha256Digest::parse_canonical(&expected.digest) else {
        return false;
    };
    if Sha256Digest::from_bytes(bytes) != expected_digest {
        return false;
    }
    check_blob_payload_allowed(object_key, bytes).is_ok()
}
