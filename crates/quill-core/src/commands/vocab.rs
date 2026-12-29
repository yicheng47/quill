use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::host::Core;
use crate::sync::capture::{parse_vocab_mastery, with_synced_tx};
use crate::sync::merge::VocabMastery;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct VocabWord {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub book_title: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct VocabStats {
    pub total: i64,
    pub new_count: i64,
    pub learning_count: i64,
    pub mastered_count: i64,
    pub due_for_review: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct VocabLemmaCheck {
    pub total_count: i64,
    pub matches_this_passage: bool,
}

fn non_empty_trimmed(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

fn row_to_vocab(row: &rusqlite::Row) -> rusqlite::Result<VocabWord> {
    Ok(VocabWord {
        id: row.get(0)?,
        book_id: row.get(1)?,
        word: row.get(2)?,
        definition: row.get(3)?,
        context_sentence: row.get(4)?,
        cfi: row.get(5)?,
        mastery: row.get(6)?,
        review_count: row.get(7)?,
        next_review_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        context_explanation: row.get(11)?,
        book_title: None,
    })
}

fn row_to_vocab_with_book(row: &rusqlite::Row) -> rusqlite::Result<VocabWord> {
    Ok(VocabWord {
        id: row.get(0)?,
        book_id: row.get(1)?,
        word: row.get(2)?,
        definition: row.get(3)?,
        context_sentence: row.get(4)?,
        cfi: row.get(5)?,
        mastery: row.get(6)?,
        review_count: row.get(7)?,
        next_review_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        context_explanation: row.get(11)?,
        book_title: row.get(12)?,
    })
}

const SELECT_COLS: &str = "id, book_id, word, definition, context_sentence, cfi, mastery, review_count, next_review_at, created_at, updated_at, context_explanation";

#[allow(clippy::too_many_arguments)]
pub(crate) fn do_add_vocab_word(
    book_id: &str,
    word: &str,
    definition: &str,
    context_sentence: Option<&str>,
    context_explanation: Option<&str>,
    cfi: Option<&str>,
    db: &Db,
) -> AppResult<VocabWord> {
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp_millis();

    let word = word.trim().to_string();
    let word_lower = word.to_lowercase();
    let cfi = non_empty_trimmed(cfi).map(str::to_string);
    let context_sentence = non_empty_trimmed(context_sentence).map(str::to_string);
    let context_explanation = context_explanation.map(str::to_string);

    log::debug!("vocab: add_vocab_word book_id={book_id} word={word:?}");

    // Dedup happens inside the transaction by (book_id, lemma, cfi) —
    // falling back to (book_id, lemma, context_sentence) when incoming cfi is
    // absent (matching rows with or without stored cfi) — using Unicode
    // case-folding matching JS trim().toLowerCase().
    let vocab = with_synced_tx(db, |tx, ctx| {
        let book_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
            params![book_id],
            |r| r.get(0),
        )?;
        if !book_exists {
            return Err(AppError::Other(format!("Book not found: {book_id}")));
        }
        let candidates: Vec<VocabWord> = if let Some(cfi_val) = cfi.as_deref() {
            let mut stmt = tx.prepare(&format!(
                "SELECT {} FROM vocab_words WHERE book_id = ?1 AND TRIM(cfi) = ?2",
                SELECT_COLS
            ))?;
            let rows = stmt
                .query_map(params![book_id, cfi_val], row_to_vocab)?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        } else if let Some(ctx_val) = context_sentence.as_deref() {
            let mut stmt = tx.prepare(&format!(
                "SELECT {} FROM vocab_words WHERE book_id = ?1 AND TRIM(context_sentence) = ?2",
                SELECT_COLS
            ))?;
            let rows = stmt
                .query_map(params![book_id, ctx_val], row_to_vocab)?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        } else {
            let mut stmt = tx.prepare(&format!(
                "SELECT {} FROM vocab_words WHERE book_id = ?1 AND (cfi IS NULL OR TRIM(cfi) = '') AND (context_sentence IS NULL OR TRIM(context_sentence) = '')",
                SELECT_COLS
            ))?;
            let rows = stmt
                .query_map(params![book_id], row_to_vocab)?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let existing = candidates
            .into_iter()
            .find(|row| row.word.trim().to_lowercase() == word_lower);
        if let Some(existing) = existing {
            return Ok(existing);
        }

        tx.execute(
            "INSERT INTO vocab_words (id, book_id, word, definition, context_sentence, context_explanation, cfi, mastery, review_count, next_review_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'new', 0, NULL, ?8, ?8)",
            params![id, book_id, word, definition, context_sentence, context_explanation, cfi, now],
        )?;
        ctx.record_vocab_created(
            tx,
            &id,
            book_id,
            &word,
            definition,
            context_sentence.as_deref(),
            context_explanation.as_deref(),
            cfi.as_deref(),
            VocabMastery::New,
            None,
            0,
            now,
        )?;
        Ok(VocabWord {
            id: id.clone(),
            book_id: book_id.to_string(),
            word: word.clone(),
            definition: definition.to_string(),
            context_sentence: context_sentence.clone(),
            context_explanation: context_explanation.clone(),
            cfi: cfi.clone(),
            mastery: "new".to_string(),
            review_count: 0,
            next_review_at: None,
            created_at: now,
            updated_at: now,
            book_title: None,
        })
    })?;

    Ok(vocab)
}

pub fn add_vocab_word(
    core: &Core,
    book_id: String,
    word: String,
    definition: String,
    context_sentence: Option<String>,
    context_explanation: Option<String>,
    cfi: Option<String>,
) -> AppResult<VocabWord> {
    let vocab = do_add_vocab_word(
        &book_id,
        &word,
        &definition,
        context_sentence.as_deref(),
        context_explanation.as_deref(),
        cfi.as_deref(),
        &core.db,
    )?;
    let mut affected = crate::sync::reconcile::AffectedIds::default();
    affected.vocab_ids.insert(vocab.id.clone());
    affected.book_ids.insert(vocab.book_id.clone());
    crate::sync::reader_state::emit_affected_ids(core, &affected);
    Ok(vocab)
}

pub(crate) fn do_remove_vocab_word_with_prune(
    id: &str,
    db: &Db,
) -> AppResult<crate::sync::reader_state::PrunedAncestors> {
    with_synced_tx(db, |tx, ctx| {
        crate::sync::reader_state::ensure_no_unreviewed_survival_on(tx, "vocab_word", id)?;
        let book_id: Option<String> = tx
            .query_row(
                "SELECT book_id FROM vocab_words WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let deleted = tx.execute("DELETE FROM vocab_words WHERE id = ?1", params![id])?;
        if deleted > 0 {
            ctx.record_vocab_deleted(tx, id)?;
            return crate::sync::reader_state::prune_newly_suppressed_ancestors_on(
                tx,
                book_id.as_deref(),
                None,
                None,
            );
        }
        Ok(crate::sync::reader_state::PrunedAncestors::default())
    })
}

#[cfg(test)]
pub(crate) fn do_remove_vocab_word(id: &str, db: &Db) -> AppResult<()> {
    let pruned = do_remove_vocab_word_with_prune(id, db)?;
    crate::sync::reader_state::unlink_pruned_book_files_on_db(db, &pruned.deleted_book_files);
    Ok(())
}

pub fn remove_vocab_word(core: &Core, id: String) -> AppResult<()> {
    let book_id: Option<String> = core
        .db
        .reader()
        .query_row("SELECT book_id FROM vocab_words WHERE id = ?1", params![id], |r| {
            r.get(0)
        })
        .ok();
    let pruned = do_remove_vocab_word_with_prune(&id, &core.db)?;
    let pruned_affected = crate::sync::reader_state::finalize_pruned_ancestors(core, pruned);
    let mut affected = crate::sync::reconcile::AffectedIds::default();
    affected.vocab_ids.insert(id);
    if let Some(bid) = book_id {
        affected.book_ids.insert(bid);
    }
    affected.merge_from(&pruned_affected);
    crate::sync::reader_state::emit_affected_ids(core, &affected);
    Ok(())
}

pub(crate) fn query_vocab_words(db: &Db, book_id: &str) -> AppResult<Vec<VocabWord>> {
    let conn = db.reader();
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM vocab_words WHERE book_id = ?1 ORDER BY created_at DESC",
        SELECT_COLS
    ))?;
    let words = stmt
        .query_map(params![book_id], row_to_vocab)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(words)
}

pub fn list_vocab_words(core: &Core, book_id: String) -> AppResult<Vec<VocabWord>> {
    query_vocab_words(&core.db, &book_id)
}

pub fn check_vocab_exists(core: &Core, book_id: String, word: String) -> AppResult<Option<String>> {
    let conn = core.db.reader();
    let mut stmt = conn.prepare(
        "SELECT id FROM vocab_words WHERE book_id = ?1 AND word = ?2 COLLATE NOCASE LIMIT 1",
    )?;
    let id: Option<String> = stmt
        .query_map(params![book_id, word], |row| row.get(0))?
        .next()
        .transpose()?;
    Ok(id)
}

pub fn check_vocab_lemma(
    core: &Core,
    lemma: String,
    book_id: Option<String>,
    cfi: Option<String>,
    context_sentence: Option<String>,
) -> AppResult<VocabLemmaCheck> {
    let target_lower = lemma.trim().to_lowercase();
    if target_lower.is_empty() {
        return Ok(VocabLemmaCheck {
            total_count: 0,
            matches_this_passage: false,
        });
    }

    let req_book = non_empty_trimmed(book_id.as_deref());
    let req_cfi = non_empty_trimmed(cfi.as_deref());
    let req_ctx = non_empty_trimmed(context_sentence.as_deref());

    let conn = core.db.reader();
    let mut stmt =
        conn.prepare("SELECT book_id, word, cfi, context_sentence FROM vocab_words")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut total_count = 0i64;
    let mut matches_this_passage = false;
    for (row_book, row_word, row_cfi, row_ctx) in rows {
        if row_word.trim().to_lowercase() != target_lower {
            continue;
        }
        total_count += 1;
        if matches_this_passage {
            continue;
        }
        let Some(bid) = req_book else {
            continue;
        };
        if row_book != bid {
            continue;
        }
        let stored_cfi = non_empty_trimmed(row_cfi.as_deref());
        let stored_ctx = non_empty_trimmed(row_ctx.as_deref());
        if let Some(cfi_val) = req_cfi {
            if stored_cfi == Some(cfi_val) {
                matches_this_passage = true;
            }
        } else if let Some(ctx_val) = req_ctx {
            if stored_ctx == Some(ctx_val) {
                matches_this_passage = true;
            }
        } else if stored_cfi.is_none() && stored_ctx.is_none() {
            matches_this_passage = true;
        }
    }

    Ok(VocabLemmaCheck {
        total_count,
        matches_this_passage,
    })
}

pub(crate) fn do_remove_vocab_lemma_with_prune(
    word: &str,
    db: &Db,
) -> AppResult<(usize, Vec<String>, crate::sync::reader_state::PrunedAncestors)> {
    let target_lower = word.trim().to_lowercase();
    if target_lower.is_empty() {
        return Ok((0, Vec::new(), crate::sync::reader_state::PrunedAncestors::default()));
    }
    with_synced_tx(db, |tx, ctx| {
        let mut matches: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT id, book_id, word FROM vocab_words")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .filter(|(_, _, w)| w.trim().to_lowercase() == target_lower)
                .map(|(id, book_id, _)| (id, book_id))
                .collect()
        };
        matches.sort_by(|a, b| a.0.cmp(&b.0));

        // Check survival across EVERY matching encounter in EVERY book before
        // deleting any row so a filtered UI view can never delete a hidden survivor.
        for (id, _) in &matches {
            crate::sync::reader_state::ensure_no_unreviewed_survival_on(tx, "vocab_word", id)?;
        }

        let mut deleted_ids = Vec::with_capacity(matches.len());
        let mut book_ids = std::collections::BTreeSet::new();
        for (id, book_id) in &matches {
            let deleted = tx.execute("DELETE FROM vocab_words WHERE id = ?1", params![id])?;
            if deleted > 0 {
                ctx.record_vocab_deleted(tx, id)?;
                deleted_ids.push(id.clone());
                book_ids.insert(book_id.clone());
            }
        }

        let mut total_pruned = crate::sync::reader_state::PrunedAncestors::default();
        for bid in book_ids {
            let pruned = crate::sync::reader_state::prune_newly_suppressed_ancestors_on(
                tx,
                Some(&bid),
                None,
                None,
            )?;
            total_pruned.affected.merge_from(&pruned.affected);
            total_pruned
                .deleted_book_files
                .extend(pruned.deleted_book_files);
        }

        Ok((matches.len(), deleted_ids, total_pruned))
    })
}

#[cfg(test)]
pub(crate) fn do_remove_vocab_lemma(word: &str, db: &Db) -> AppResult<usize> {
    let (count, _, pruned) = do_remove_vocab_lemma_with_prune(word, db)?;
    crate::sync::reader_state::unlink_pruned_book_files_on_db(db, &pruned.deleted_book_files);
    Ok(count)
}

pub fn remove_vocab_lemma(core: &Core, word: String) -> AppResult<usize> {
    let (count, deleted_ids, pruned) = do_remove_vocab_lemma_with_prune(&word, &core.db)?;
    let pruned_affected = crate::sync::reader_state::finalize_pruned_ancestors(core, pruned);
    if !deleted_ids.is_empty() || !pruned_affected.is_empty() {
        let mut affected = crate::sync::reconcile::AffectedIds::default();
        affected.vocab_ids.extend(deleted_ids);
        affected.merge_from(&pruned_affected);
        crate::sync::reader_state::emit_affected_ids(core, &affected);
    }
    Ok(count)
}

pub fn list_all_vocab_words(core: &Core) -> AppResult<Vec<VocabWord>> {
    let conn = core.db.reader();
    let mut stmt = conn.prepare(
        "SELECT v.id, v.book_id, v.word, v.definition, v.context_sentence, v.cfi, v.mastery, v.review_count, v.next_review_at, v.created_at, v.updated_at, v.context_explanation, b.title FROM vocab_words v LEFT JOIN books b ON v.book_id = b.id ORDER BY v.created_at DESC"
    )?;
    let words = stmt
        .query_map([], row_to_vocab_with_book)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(words)
}

pub(crate) fn do_update_vocab_mastery(
    id: &str,
    mastery: &str,
    next_review_at: Option<i64>,
    db: &Db,
) -> AppResult<()> {
    let parsed_mastery = parse_vocab_mastery(mastery)?;
    let now = chrono::Utc::now().timestamp_millis();
    with_synced_tx(db, |tx, ctx| {
        let updated = tx.execute(
            "UPDATE vocab_words SET mastery = ?1, next_review_at = ?2, review_count = review_count + 1, updated_at = ?3 WHERE id = ?4",
            params![parsed_mastery.as_str(), next_review_at, now, id],
        )?;
        if updated > 0 {
            ctx.record_vocab_reviewed(tx, id, parsed_mastery, next_review_at)?;
        }
        Ok(())
    })
}

pub fn update_vocab_mastery(
    core: &Core,
    id: String,
    mastery: String,
    next_review_at: Option<i64>,
) -> AppResult<()> {
    let book_id: Option<String> = core
        .db
        .reader()
        .query_row("SELECT book_id FROM vocab_words WHERE id = ?1", params![id], |r| {
            r.get(0)
        })
        .ok();
    do_update_vocab_mastery(&id, &mastery, next_review_at, &core.db)?;
    let mut affected = crate::sync::reconcile::AffectedIds::default();
    affected.vocab_ids.insert(id);
    if let Some(bid) = book_id {
        affected.book_ids.insert(bid);
    }
    crate::sync::reader_state::emit_affected_ids(core, &affected);
    Ok(())
}

pub(crate) fn query_vocab_due(db: &Db) -> AppResult<Vec<VocabWord>> {
    let conn = db.reader();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM vocab_words WHERE next_review_at IS NOT NULL AND next_review_at <= ?1 ORDER BY next_review_at ASC",
        SELECT_COLS
    ))?;
    let words = stmt
        .query_map(params![now_ms], row_to_vocab)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(words)
}

pub fn list_vocab_due_for_review(core: &Core) -> AppResult<Vec<VocabWord>> {
    query_vocab_due(&core.db)
}

pub(crate) fn query_vocab_stats(db: &Db) -> AppResult<VocabStats> {
    let conn = db.reader();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM vocab_words", [], |r| r.get(0))?;
    let new_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM vocab_words WHERE mastery = 'new'",
        [],
        |r| r.get(0),
    )?;
    let learning_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM vocab_words WHERE mastery = 'learning'",
        [],
        |r| r.get(0),
    )?;
    let mastered_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM vocab_words WHERE mastery = 'mastered'",
        [],
        |r| r.get(0),
    )?;
    let due_for_review: i64 = conn.query_row(
        "SELECT COUNT(*) FROM vocab_words WHERE next_review_at IS NOT NULL AND next_review_at <= ?1",
        params![now_ms],
        |r| r.get(0),
    )?;
    Ok(VocabStats {
        total,
        new_count,
        learning_count,
        mastered_count,
        due_for_review,
    })
}

pub fn get_vocab_stats(core: &Core) -> AppResult<VocabStats> {
    query_vocab_stats(&core.db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{boot, BootConfig, ShellHost};
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;

    struct NoopHost;
    impl ShellHost for NoopHost {
        fn emit(&self, _event: &str, _payload: serde_json::Value) {}
        fn emit_to(&self, _window: &str, _event: &str, _payload: serde_json::Value) {}
        fn open_url(&self, _url: &str) -> AppResult<()> {
            Ok(())
        }
        fn reveal_path(&self, _path: &Path) -> AppResult<()> {
            Ok(())
        }
    }

    fn setup_core() -> (TempDir, Arc<Core>) {
        let dir = TempDir::new().unwrap();
        let core = boot(
            BootConfig {
                app_data_base_dir: dir.path().join("appdata"),
                log_dir: dir.path().join("logs"),
                is_dev: true,
                mcp_binary_path: dir.path().join("quill-mcp"),
                pdfium_path: None,
                dict_path: None,
                expected_identity: None,
            },
            Arc::new(NoopHost),
        )
        .unwrap();

        let conn = core.db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        for bid in ["b1", "b2"] {
            conn.execute(
                "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
                 VALUES (?1, ?2, 'Author', 'books/test.epub', 'epub', 'reading', 0, ?3, ?3)",
                params![bid, format!("Book {bid}"), now],
            )
            .unwrap();
        }
        drop(conn);
        (dir, core)
    }

    #[test]
    fn allows_multiple_encounters_under_one_lemma_and_dedupes_identical_passage() {
        let (_dir, core) = setup_core();

        let e1 = add_vocab_word(
            &core,
            "b1".into(),
            "mortify".into(),
            "/ˈmɔːr.tɪ.faɪ/ verb. Humiliate.".into(),
            Some("I am mortifying myself.".into()),
            Some("Note 1".into()),
            Some("epubcfi(/6/4!/4/2)".into()),
        )
        .unwrap();

        // Identical (book_id, word, cfi) is idempotent
        let dup = add_vocab_word(
            &core,
            "b1".into(),
            "Mortify".into(),
            "Other def".into(),
            Some("I am mortifying myself.".into()),
            None,
            Some("epubcfi(/6/4!/4/2)".into()),
        )
        .unwrap();
        assert_eq!(dup.id, e1.id);

        // Different CFI in same book inserts a second encounter
        let e2 = add_vocab_word(
            &core,
            "b1".into(),
            "mortify".into(),
            "/ˈmɔːr.tɪ.faɪ/ verb. Humiliate.".into(),
            Some("She felt mortified.".into()),
            Some("Note 2".into()),
            Some("epubcfi(/6/8!/4/6)".into()),
        )
        .unwrap();
        assert_ne!(e2.id, e1.id);

        // Different book with no CFI falls back to context_sentence dedup
        let e3 = add_vocab_word(
            &core,
            "b2".into(),
            "mortify".into(),
            "/ˈmɔːr.tɪ.faɪ/ verb. Humiliate.".into(),
            Some("Utterly mortified on the landing.".into()),
            None,
            None,
        )
        .unwrap();
        let dup_ctx = add_vocab_word(
            &core,
            "b2".into(),
            "mortify".into(),
            "/ˈmɔːr.tɪ.faɪ/ verb. Humiliate.".into(),
            Some("Utterly mortified on the landing.".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(dup_ctx.id, e3.id);

        // Different context_sentence when cfi is None inserts cleanly
        let e4 = add_vocab_word(
            &core,
            "b2".into(),
            "mortify".into(),
            "/ˈmɔːr.tɪ.faɪ/ verb. Humiliate.".into(),
            Some("Another mortifying scene.".into()),
            None,
            None,
        )
        .unwrap();
        assert_ne!(e4.id, e3.id);

        // check_vocab_lemma reports total across all books + passage-level match
        let hit_cfi = check_vocab_lemma(
            &core,
            "mortify".into(),
            Some("b1".into()),
            Some("epubcfi(/6/4!/4/2)".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            hit_cfi,
            VocabLemmaCheck {
                total_count: 4,
                matches_this_passage: true,
            }
        );

        let miss_cfi = check_vocab_lemma(
            &core,
            "mortify".into(),
            Some("b1".into()),
            Some("epubcfi(/6/99!/4/2)".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            miss_cfi,
            VocabLemmaCheck {
                total_count: 4,
                matches_this_passage: false,
            }
        );

        let hit_ctx = check_vocab_lemma(
            &core,
            "mortify".into(),
            Some("b2".into()),
            None,
            Some("Utterly mortified on the landing.".into()),
        )
        .unwrap();
        assert_eq!(
            hit_ctx,
            VocabLemmaCheck {
                total_count: 4,
                matches_this_passage: true,
            }
        );

        // Keep unrelated word intact when removing lemma
        add_vocab_word(
            &core,
            "b1".into(),
            "palimpsest".into(),
            "noun. Reused manuscript.".into(),
            None,
            None,
            None,
        )
        .unwrap();

        let removed = remove_vocab_lemma(&core, "MORTIFY".into()).unwrap();
        assert_eq!(removed, 4);

        let remaining = list_all_vocab_words(&core).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].word, "palimpsest");
    }

    #[test]
    fn no_cfi_fallback_matches_stored_cfi_rows_and_unicode_lemmas_fold_case_consistently() {
        let (_dir, core) = setup_core();

        // Save with a CFI + context sentence
        let saved = add_vocab_word(
            &core,
            "b1".into(),
            "École".into(),
            "/ekɔl/ noun. School.".into(),
            Some("She attended the École des Beaux-Arts.".into()),
            None,
            Some("epubcfi(/6/2!/4/2)".into()),
        )
        .unwrap();

        // Check without CFI (sentence-only fallback) AND lowercase Unicode lemma -> must match!
        let check = check_vocab_lemma(
            &core,
            "école".into(),
            Some("b1".into()),
            None,
            Some("She attended the École des Beaux-Arts.".into()),
        )
        .unwrap();
        assert_eq!(
            check,
            VocabLemmaCheck {
                total_count: 1,
                matches_this_passage: true,
            }
        );

        // Re-saving without CFI for the exact same book+lemma+sentence is idempotent
        let dup = add_vocab_word(
            &core,
            "b1".into(),
            "école".into(),
            "dup".into(),
            Some("She attended the École des Beaux-Arts.".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(dup.id, saved.id);

        // Whole-group removal with lowercase Unicode folds `École` cleanly
        let removed = remove_vocab_lemma(&core, "école".into()).unwrap();
        assert_eq!(removed, 1);
        assert!(list_all_vocab_words(&core).unwrap().is_empty());
    }
}
