use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::db::Db;

use super::{
    AuthoringPair, BookFormat, ContentRef, LifecycleState, MergeResult, ReadingPosition,
    ReadingStatus, Replica, ReplicaProjection, ReplicaState, SyncDomain, VocabMastery, WriterId,
};

pub const FIXTURE_SCHEMA_VERSION_M2A: u32 = 1;
pub const FIXTURE_SCHEMA_VERSION_M2B: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaSpec {
    pub writer_id: WriterId,
    pub starting_counter: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starts_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FixtureEdit {
    // M2a edits
    MarkFinished {
        replica: String,
        book_id: String,
    },
    MarkUnread {
        replica: String,
        book_id: String,
    },
    MarkReading {
        replica: String,
        book_id: String,
    },
    OpenBook {
        replica: String,
        book_id: String,
    },
    CloseBook {
        replica: String,
        book_id: String,
    },
    RelocateReadingState {
        replica: String,
        book_id: String,
        progress: u8,
        locator: Option<String>,
    },
    RereadReadingState {
        replica: String,
        book_id: String,
        progress: u8,
        locator: Option<String>,
    },
    ResolveReadingState {
        replica: String,
        book_id: String,
        status: ReadingStatus,
        progress: u8,
        locator: Option<String>,
        shown_authors: Vec<AuthoringPair>,
    },
    SetHighlightColor {
        replica: String,
        highlight_id: String,
        color: String,
    },
    SetHighlightNote {
        replica: String,
        highlight_id: String,
        note: Option<String>,
    },
    ResolveHighlightNote {
        replica: String,
        highlight_id: String,
        note: Option<String>,
        shown_authors: Vec<AuthoringPair>,
    },
    SyncPair {
        from: String,
        to: String,
    },

    // M2b edits
    SyncDomains {
        from: String,
        to: String,
        domains: Vec<SyncDomain>,
    },
    CreateBook {
        replica: String,
        id: String,
        format: BookFormat,
        file_ref: ContentRef,
        cover_ref: Option<ContentRef>,
        created_at: i64,
        title: String,
        author: String,
        description: Option<String>,
        genre: Option<String>,
        initial_position: Option<ReadingPosition>,
    },
    SetBookTitle {
        replica: String,
        book_id: String,
        title: String,
    },
    SetBookAuthor {
        replica: String,
        book_id: String,
        author: String,
    },
    SetBookDescription {
        replica: String,
        book_id: String,
        description: Option<String>,
    },
    SetBookGenre {
        replica: String,
        book_id: String,
        genre: Option<String>,
    },
    DeleteBook {
        replica: String,
        book_id: String,
    },
    KeepBook {
        replica: String,
        book_id: String,
        shown_deletions: Vec<AuthoringPair>,
    },
    CreateHighlight {
        replica: String,
        id: String,
        book_id: String,
        cfi_range: String,
        text_content: Option<String>,
        color: String,
        note: Option<String>,
        created_at: Option<i64>,
    },
    DeleteHighlight {
        replica: String,
        highlight_id: String,
    },
    KeepHighlight {
        replica: String,
        highlight_id: String,
        shown_deletions: Vec<AuthoringPair>,
    },
    CreateBookmark {
        replica: String,
        id: String,
        book_id: String,
        cfi: String,
        label: Option<String>,
        created_at: i64,
    },
    SetBookmarkLabel {
        replica: String,
        bookmark_id: String,
        label: Option<String>,
    },
    DeleteBookmark {
        replica: String,
        bookmark_id: String,
    },
    KeepBookmark {
        replica: String,
        bookmark_id: String,
        shown_deletions: Vec<AuthoringPair>,
    },
    CreateVocabWord {
        replica: String,
        id: String,
        book_id: String,
        word: String,
        definition: String,
        context_sentence: Option<String>,
        context_explanation: Option<String>,
        cfi: Option<String>,
        created_at: i64,
    },
    ReviewVocabWord {
        replica: String,
        vocab_id: String,
        mastery: VocabMastery,
        next_review_at: Option<i64>,
    },
    DeleteVocabWord {
        replica: String,
        vocab_id: String,
    },
    KeepVocabWord {
        replica: String,
        vocab_id: String,
        shown_deletions: Vec<AuthoringPair>,
    },
    CreateCollection {
        replica: String,
        id: String,
        name: String,
        sort_order: i32,
        created_at: i64,
    },
    RenameCollection {
        replica: String,
        collection_id: String,
        name: String,
    },
    SetCollectionSortOrder {
        replica: String,
        collection_id: String,
        sort_order: i32,
    },
    DeleteCollection {
        replica: String,
        collection_id: String,
    },
    KeepCollection {
        replica: String,
        collection_id: String,
        shown_deletions: Vec<AuthoringPair>,
    },
    AddBookToCollection {
        replica: String,
        collection_id: String,
        book_id: String,
    },
    RemoveBookFromCollection {
        replica: String,
        collection_id: String,
        book_id: String,
    },
    CreateChat {
        replica: String,
        id: String,
        book_id: String,
        title: String,
        model: Option<String>,
        pinned: bool,
        metadata: Option<String>,
        created_at: i64,
    },
    RenameChat {
        replica: String,
        chat_id: String,
        title: String,
    },
    SetChatPinned {
        replica: String,
        chat_id: String,
        pinned: bool,
    },
    DeleteChat {
        replica: String,
        chat_id: String,
    },
    KeepChat {
        replica: String,
        chat_id: String,
        shown_deletions: Vec<AuthoringPair>,
    },
    AddChatMessage {
        replica: String,
        id: String,
        chat_id: String,
        role: String,
        content: String,
        context: Option<String>,
        metadata: Option<String>,
        created_at: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureExpected {
    pub replica_counters: BTreeMap<String, u64>,
    pub state: ReplicaState,
    pub projected: ReplicaProjection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeFixture {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub replicas: BTreeMap<String, ReplicaSpec>,
    pub initial_state: ReplicaState,
    pub edits: Vec<FixtureEdit>,
    pub delivery_orders: Vec<Vec<String>>,
    pub expected: FixtureExpected,
}

pub fn load_fixture(json: &str) -> MergeFixture {
    let fixture: MergeFixture =
        serde_json::from_str(json).expect("fixture JSON should deserialize cleanly");
    assert!(
        fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2A
            || fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2B,
        "fixture {} has unsupported schema_version {}",
        fixture.id,
        fixture.schema_version
    );
    fixture
}

fn project_for_schema(schema_version: u32, state: &ReplicaState) -> ReplicaProjection {
    if schema_version == FIXTURE_SCHEMA_VERSION_M2A {
        state.project_m2a()
    } else {
        state.project()
    }
}

fn replica_mut<'a>(replicas: &'a mut BTreeMap<String, Replica>, name: &str) -> &'a mut Replica {
    replicas
        .get_mut(name)
        .unwrap_or_else(|| panic!("unknown replica {name}"))
}

fn apply_edit(replicas: &mut BTreeMap<String, Replica>, edit: &FixtureEdit) -> MergeResult<()> {
    match edit {
        FixtureEdit::MarkFinished { replica, book_id } => {
            replica_mut(replicas, replica).mark_finished(book_id)?;
        }
        FixtureEdit::MarkUnread { replica, book_id } => {
            replica_mut(replicas, replica).mark_unread(book_id)?;
        }
        FixtureEdit::MarkReading { replica, book_id } => {
            replica_mut(replicas, replica).mark_reading(book_id)?;
        }
        FixtureEdit::OpenBook { replica, book_id } => {
            replica_mut(replicas, replica).open_book(book_id)?;
        }
        FixtureEdit::CloseBook { replica, book_id } => {
            replica_mut(replicas, replica).close_book(book_id);
        }
        FixtureEdit::RelocateReadingState {
            replica,
            book_id,
            progress,
            locator,
        } => {
            replica_mut(replicas, replica).relocate_reading_state(
                book_id,
                *progress,
                locator.clone(),
            )?;
        }
        FixtureEdit::RereadReadingState {
            replica,
            book_id,
            progress,
            locator,
        } => {
            replica_mut(replicas, replica).reread_reading_state(
                book_id,
                *progress,
                locator.clone(),
            )?;
        }
        FixtureEdit::ResolveReadingState {
            replica,
            book_id,
            status,
            progress,
            locator,
            shown_authors,
        } => {
            let pos = ReadingPosition::new(*status, *progress, locator.clone())?;
            replica_mut(replicas, replica).resolve_reading_state(book_id, pos, shown_authors)?;
        }
        FixtureEdit::SetHighlightColor {
            replica,
            highlight_id,
            color,
        } => {
            replica_mut(replicas, replica).set_highlight_color(highlight_id, color.clone())?;
        }
        FixtureEdit::SetHighlightNote {
            replica,
            highlight_id,
            note,
        } => {
            replica_mut(replicas, replica).set_highlight_note(highlight_id, note.clone())?;
        }
        FixtureEdit::ResolveHighlightNote {
            replica,
            highlight_id,
            note,
            shown_authors,
        } => {
            replica_mut(replicas, replica).resolve_highlight_note(
                highlight_id,
                note.clone(),
                shown_authors,
            )?;
        }
        FixtureEdit::SyncPair { from, to } => {
            let snapshot = replicas
                .get(from)
                .unwrap_or_else(|| panic!("unknown source replica {from}"))
                .state()
                .clone();
            replica_mut(replicas, to).merge_from(&snapshot)?;
        }
        FixtureEdit::SyncDomains { from, to, domains } => {
            let snapshot = replicas
                .get(from)
                .unwrap_or_else(|| panic!("unknown source replica {from}"))
                .state()
                .filter_domains(domains);
            replica_mut(replicas, to).merge_from(&snapshot)?;
        }
        FixtureEdit::CreateBook {
            replica,
            id,
            format,
            file_ref,
            cover_ref,
            created_at,
            title,
            author,
            description,
            genre,
            initial_position,
        } => {
            replica_mut(replicas, replica).create_book(
                id.clone(),
                *format,
                file_ref.clone(),
                cover_ref.clone(),
                *created_at,
                title.clone(),
                author.clone(),
                description.clone(),
                genre.clone(),
                initial_position.clone(),
            )?;
        }
        FixtureEdit::SetBookTitle {
            replica,
            book_id,
            title,
        } => {
            replica_mut(replicas, replica).set_book_title(book_id, title.clone())?;
        }
        FixtureEdit::SetBookAuthor {
            replica,
            book_id,
            author,
        } => {
            replica_mut(replicas, replica).set_book_author(book_id, author.clone())?;
        }
        FixtureEdit::SetBookDescription {
            replica,
            book_id,
            description,
        } => {
            replica_mut(replicas, replica).set_book_description(book_id, description.clone())?;
        }
        FixtureEdit::SetBookGenre {
            replica,
            book_id,
            genre,
        } => {
            replica_mut(replicas, replica).set_book_genre(book_id, genre.clone())?;
        }
        FixtureEdit::DeleteBook { replica, book_id } => {
            replica_mut(replicas, replica).delete_book(book_id)?;
        }
        FixtureEdit::KeepBook {
            replica,
            book_id,
            shown_deletions,
        } => {
            replica_mut(replicas, replica).keep_book(book_id, shown_deletions)?;
        }
        FixtureEdit::CreateHighlight {
            replica,
            id,
            book_id,
            cfi_range,
            text_content,
            color,
            note,
            created_at,
        } => {
            replica_mut(replicas, replica).create_highlight(
                id.clone(),
                book_id.clone(),
                cfi_range.clone(),
                text_content.clone(),
                color.clone(),
                note.clone(),
                *created_at,
            )?;
        }
        FixtureEdit::DeleteHighlight {
            replica,
            highlight_id,
        } => {
            replica_mut(replicas, replica).delete_highlight(highlight_id)?;
        }
        FixtureEdit::KeepHighlight {
            replica,
            highlight_id,
            shown_deletions,
        } => {
            replica_mut(replicas, replica).keep_highlight(highlight_id, shown_deletions)?;
        }
        FixtureEdit::CreateBookmark {
            replica,
            id,
            book_id,
            cfi,
            label,
            created_at,
        } => {
            replica_mut(replicas, replica).create_bookmark(
                id.clone(),
                book_id.clone(),
                cfi.clone(),
                label.clone(),
                *created_at,
            )?;
        }
        FixtureEdit::SetBookmarkLabel {
            replica,
            bookmark_id,
            label,
        } => {
            replica_mut(replicas, replica).set_bookmark_label(bookmark_id, label.clone())?;
        }
        FixtureEdit::DeleteBookmark {
            replica,
            bookmark_id,
        } => {
            replica_mut(replicas, replica).delete_bookmark(bookmark_id)?;
        }
        FixtureEdit::KeepBookmark {
            replica,
            bookmark_id,
            shown_deletions,
        } => {
            replica_mut(replicas, replica).keep_bookmark(bookmark_id, shown_deletions)?;
        }
        FixtureEdit::CreateVocabWord {
            replica,
            id,
            book_id,
            word,
            definition,
            context_sentence,
            context_explanation,
            cfi,
            created_at,
        } => {
            replica_mut(replicas, replica).create_vocab_word(
                id.clone(),
                book_id.clone(),
                word.clone(),
                definition.clone(),
                context_sentence.clone(),
                context_explanation.clone(),
                cfi.clone(),
                *created_at,
            )?;
        }
        FixtureEdit::ReviewVocabWord {
            replica,
            vocab_id,
            mastery,
            next_review_at,
        } => {
            replica_mut(replicas, replica).review_vocab_word(
                vocab_id,
                *mastery,
                *next_review_at,
            )?;
        }
        FixtureEdit::DeleteVocabWord { replica, vocab_id } => {
            replica_mut(replicas, replica).delete_vocab_word(vocab_id)?;
        }
        FixtureEdit::KeepVocabWord {
            replica,
            vocab_id,
            shown_deletions,
        } => {
            replica_mut(replicas, replica).keep_vocab_word(vocab_id, shown_deletions)?;
        }
        FixtureEdit::CreateCollection {
            replica,
            id,
            name,
            sort_order,
            created_at,
        } => {
            replica_mut(replicas, replica).create_collection(
                id.clone(),
                name.clone(),
                *sort_order,
                *created_at,
            )?;
        }
        FixtureEdit::RenameCollection {
            replica,
            collection_id,
            name,
        } => {
            replica_mut(replicas, replica).rename_collection(collection_id, name.clone())?;
        }
        FixtureEdit::SetCollectionSortOrder {
            replica,
            collection_id,
            sort_order,
        } => {
            replica_mut(replicas, replica).set_collection_sort_order(collection_id, *sort_order)?;
        }
        FixtureEdit::DeleteCollection {
            replica,
            collection_id,
        } => {
            replica_mut(replicas, replica).delete_collection(collection_id)?;
        }
        FixtureEdit::KeepCollection {
            replica,
            collection_id,
            shown_deletions,
        } => {
            replica_mut(replicas, replica).keep_collection(collection_id, shown_deletions)?;
        }
        FixtureEdit::AddBookToCollection {
            replica,
            collection_id,
            book_id,
        } => {
            replica_mut(replicas, replica).add_book_to_collection(collection_id, book_id)?;
        }
        FixtureEdit::RemoveBookFromCollection {
            replica,
            collection_id,
            book_id,
        } => {
            replica_mut(replicas, replica).remove_book_from_collection(collection_id, book_id)?;
        }
        FixtureEdit::CreateChat {
            replica,
            id,
            book_id,
            title,
            model,
            pinned,
            metadata,
            created_at,
        } => {
            replica_mut(replicas, replica).create_chat(
                id.clone(),
                book_id.clone(),
                title.clone(),
                model.clone(),
                *pinned,
                metadata.clone(),
                *created_at,
            )?;
        }
        FixtureEdit::RenameChat {
            replica,
            chat_id,
            title,
        } => {
            replica_mut(replicas, replica).rename_chat(chat_id, title.clone())?;
        }
        FixtureEdit::SetChatPinned {
            replica,
            chat_id,
            pinned,
        } => {
            replica_mut(replicas, replica).set_chat_pinned(chat_id, *pinned)?;
        }
        FixtureEdit::DeleteChat { replica, chat_id } => {
            replica_mut(replicas, replica).delete_chat(chat_id)?;
        }
        FixtureEdit::KeepChat {
            replica,
            chat_id,
            shown_deletions,
        } => {
            replica_mut(replicas, replica).keep_chat(chat_id, shown_deletions)?;
        }
        FixtureEdit::AddChatMessage {
            replica,
            id,
            chat_id,
            role,
            content,
            context,
            metadata,
            created_at,
        } => {
            replica_mut(replicas, replica).add_chat_message(
                id.clone(),
                chat_id.clone(),
                role.clone(),
                content.clone(),
                context.clone(),
                metadata.clone(),
                *created_at,
            )?;
        }
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Temporary SQLite readback (M2a + M2b)
// -----------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct ProjectedM2aBookRow {
    status: String,
    progress: i32,
    locator: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedHighlightRow {
    book_id: String,
    cfi_range: String,
    color: String,
    note: Option<String>,
    text_content: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct M2aSqliteSnapshot {
    books: BTreeMap<String, ProjectedM2aBookRow>,
    highlights: BTreeMap<String, (String, Option<String>)>,
}

fn project_m2a_into_temp_sqlite(
    state: &ReplicaState,
    projection: &ReplicaProjection,
) -> M2aSqliteSnapshot {
    let dir = TempDir::new().expect("temp dir");
    let db = Db::init(dir.path()).expect("init temp sqlite db");

    db.with_tx(|tx| {
        let mut book_ids: BTreeSet<&str> =
            state.reading_states.keys().map(String::as_str).collect();
        for highlight in state.highlights.values() {
            book_ids.insert(highlight.book_id.as_str());
        }

        for book_id in book_ids {
            tx.execute(
                "INSERT INTO books (id, title, author, file_path, format, status, progress, current_cfi, created_at, updated_at)
                 VALUES (?1, 'Synthetic Book', 'Synthetic Author', 'books/synthetic.epub', 'epub', 'unread', 0, NULL, 1000, 1000)",
                params![book_id],
            )?;
        }

        for highlight in state.highlights.values() {
            tx.execute(
                "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'yellow', NULL, ?4, 1000, 1000)",
                params![
                    highlight.id,
                    highlight.book_id,
                    highlight.cfi_range,
                    highlight.text_content
                ],
            )?;
        }

        for (book_id, rs) in &projection.reading_states {
            if let Some(pos) = &rs.projected {
                tx.execute(
                    "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3 WHERE id = ?4",
                    params![pos.status.as_str(), i32::from(pos.progress), pos.locator, book_id],
                )?;
            }
        }

        for (highlight_id, hl) in &projection.highlights {
            let color = hl.color.as_deref().unwrap_or("yellow");
            tx.execute(
                "UPDATE highlights SET color = ?1, note = ?2 WHERE id = ?3",
                params![color, hl.note, highlight_id],
            )?;
        }

        Ok(())
    })
    .expect("project m2a into temp sqlite");

    let conn = db.reader();

    let mut books = BTreeMap::new();
    for book_id in projection.reading_states.keys() {
        let row = conn
            .query_row(
                "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
                params![book_id],
                |r| {
                    Ok(ProjectedM2aBookRow {
                        status: r.get(0)?,
                        progress: r.get(1)?,
                        locator: r.get(2)?,
                    })
                },
            )
            .expect("query projected book row");
        books.insert(book_id.clone(), row);
    }

    let mut highlights = BTreeMap::new();
    for highlight_id in projection.highlights.keys() {
        let row = conn
            .query_row(
                "SELECT color, note FROM highlights WHERE id = ?1",
                params![highlight_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .expect("query projected highlight row");
        highlights.insert(highlight_id.clone(), row);
    }

    M2aSqliteSnapshot { books, highlights }
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedM2bBookRow {
    title: String,
    author: String,
    description: Option<String>,
    genre: Option<String>,
    format: String,
    status: String,
    progress: i32,
    locator: Option<String>,
    created_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedBookmarkRow {
    book_id: String,
    cfi: String,
    label: Option<String>,
    created_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedVocabRow {
    book_id: String,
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

#[derive(Debug, PartialEq, Eq)]
struct ProjectedCollectionRow {
    id: String,
    name: String,
    sort_order: i32,
    created_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectedChatRow {
    book_id: String,
    title: String,
    model: Option<String>,
    pinned: bool,
    metadata: Option<String>,
    created_at: i64,
    ordered_message_ids: Vec<String>,
    last_message: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct M2bSqliteSnapshot {
    books: BTreeMap<String, ProjectedM2bBookRow>,
    highlights: BTreeMap<String, ProjectedHighlightRow>,
    bookmarks: BTreeMap<String, ProjectedBookmarkRow>,
    vocab_words: BTreeMap<String, ProjectedVocabRow>,
    collections: Vec<ProjectedCollectionRow>,
    collection_memberships: Vec<(String, String)>,
    chats: BTreeMap<String, ProjectedChatRow>,
}

fn expected_m2b_sqlite_snapshot(
    state: &ReplicaState,
    projection: &ReplicaProjection,
) -> M2bSqliteSnapshot {
    let books = projection
        .books
        .iter()
        .map(|(book_id, book)| {
            let (status, progress, locator) = projection
                .reading_states
                .get(book_id)
                .and_then(|rs| rs.projected.as_ref())
                .map(|pos| {
                    (
                        pos.status.as_str().to_string(),
                        i32::from(pos.progress),
                        pos.locator.clone(),
                    )
                })
                .unwrap_or_else(|| ("unread".to_string(), 0, None));
            (
                book_id.clone(),
                ProjectedM2bBookRow {
                    title: book.title.clone().unwrap_or_default(),
                    author: book.author.clone().unwrap_or_default(),
                    description: book.description.clone(),
                    genre: book.genre.clone(),
                    format: book.format.as_str().to_string(),
                    status,
                    progress,
                    locator,
                    created_at: book.created_at,
                },
            )
        })
        .collect();

    let highlights = projection
        .highlights
        .iter()
        .map(|(id, hl)| {
            let record = &state.highlights[id];
            (
                id.clone(),
                ProjectedHighlightRow {
                    book_id: record.book_id.clone(),
                    cfi_range: record.cfi_range.clone(),
                    color: hl.color.clone().unwrap_or_else(|| "yellow".to_string()),
                    note: hl.note.clone(),
                    text_content: record.text_content.clone(),
                },
            )
        })
        .collect();

    let bookmarks = projection
        .bookmarks
        .iter()
        .map(|(id, bm)| {
            (
                id.clone(),
                ProjectedBookmarkRow {
                    book_id: bm.book_id.clone(),
                    cfi: bm.cfi.clone(),
                    label: bm.label.clone(),
                    created_at: bm.created_at,
                },
            )
        })
        .collect();

    let vocab_words = projection
        .vocab_words
        .iter()
        .map(|(id, vw)| {
            (
                id.clone(),
                ProjectedVocabRow {
                    book_id: vw.book_id.clone(),
                    word: vw.word.clone(),
                    definition: vw.definition.clone(),
                    context_sentence: vw.context_sentence.clone(),
                    context_explanation: vw.context_explanation.clone(),
                    cfi: vw.cfi.clone(),
                    mastery: vw.mastery.as_str().to_string(),
                    review_count: i64::try_from(vw.review_count).expect("review_count fits i64"),
                    next_review_at: vw.next_review_at,
                    created_at: vw.created_at,
                },
            )
        })
        .collect();

    let collections = projection
        .collection_order
        .iter()
        .map(|id| {
            let col = &projection.collections[id];
            ProjectedCollectionRow {
                id: col.id.clone(),
                name: col.name.clone().unwrap_or_default(),
                sort_order: col.sort_order,
                created_at: col.created_at,
            }
        })
        .collect();

    let collection_memberships = projection
        .collection_memberships
        .iter()
        .map(|m| (m.collection_id.clone(), m.book_id.clone()))
        .collect();

    let chats = projection
        .chats
        .iter()
        .map(|(id, chat)| {
            (
                id.clone(),
                ProjectedChatRow {
                    book_id: chat.book_id.clone(),
                    title: chat.title.clone().unwrap_or_default(),
                    model: chat.model.clone(),
                    pinned: chat.pinned,
                    metadata: chat.metadata.clone(),
                    created_at: chat.created_at,
                    ordered_message_ids: chat.message_ids.clone(),
                    last_message: chat.last_message.clone(),
                },
            )
        })
        .collect();

    M2bSqliteSnapshot {
        books,
        highlights,
        bookmarks,
        vocab_words,
        collections,
        collection_memberships,
        chats,
    }
}

/// Project every visible M2b record into a real temporary SQLite library,
/// verify foreign-key integrity (`PRAGMA foreign_key_check`), and read back
/// every visible table to prove deleted and unresolved-parent records never
/// leak into live SQLite tables.
fn project_m2b_into_temp_sqlite(
    state: &ReplicaState,
    projection: &ReplicaProjection,
) -> M2bSqliteSnapshot {
    let dir = TempDir::new().expect("temp dir");
    let db = Db::init(dir.path()).expect("init temp sqlite db");

    db.with_tx(|tx| {
        for (book_id, book) in &projection.books {
            let (status, progress, locator) = projection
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
            let file_path = format!("books/{}.{}", book_id, book.format.as_str());
            tx.execute(
                "INSERT INTO books (id, title, author, description, file_path, format, genre, status, progress, current_cfi, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                params![
                    book_id,
                    book.title.as_deref().unwrap_or(""),
                    book.author.as_deref().unwrap_or(""),
                    book.description,
                    file_path,
                    book.format.as_str(),
                    book.genre,
                    status,
                    progress,
                    locator,
                    book.created_at,
                ],
            )?;
        }

        for (highlight_id, hl) in &projection.highlights {
            let record = &state.highlights[highlight_id];
            tx.execute(
                "INSERT INTO highlights (id, book_id, cfi_range, color, note, text_content, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    highlight_id,
                    record.book_id,
                    record.cfi_range,
                    hl.color.as_deref().unwrap_or("yellow"),
                    hl.note,
                    record.text_content,
                    record.created_at.unwrap_or(1000),
                ],
            )?;
        }

        for (bookmark_id, bm) in &projection.bookmarks {
            tx.execute(
                "INSERT INTO bookmarks (id, book_id, cfi, label, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![bookmark_id, bm.book_id, bm.cfi, bm.label, bm.created_at],
            )?;
        }

        for (vocab_id, vw) in &projection.vocab_words {
            tx.execute(
                "INSERT INTO vocab_words (id, book_id, word, definition, context_sentence, context_explanation, cfi, mastery, review_count, next_review_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                params![
                    vocab_id,
                    vw.book_id,
                    vw.word,
                    vw.definition,
                    vw.context_sentence,
                    vw.context_explanation,
                    vw.cfi,
                    vw.mastery.as_str(),
                    i64::try_from(vw.review_count).expect("review_count fits i64"),
                    vw.next_review_at,
                    vw.created_at,
                ],
            )?;
        }

        for col in projection.collections.values() {
            tx.execute(
                "INSERT INTO collections (id, name, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)",
                params![
                    col.id,
                    col.name.as_deref().unwrap_or(""),
                    col.sort_order,
                    col.created_at,
                ],
            )?;
        }

        for membership in &projection.collection_memberships {
            tx.execute(
                "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at)
                 VALUES (?1, ?2, 1000, 1000)",
                params![membership.collection_id, membership.book_id],
            )?;
        }

        for (chat_id, chat) in &projection.chats {
            tx.execute(
                "INSERT INTO chats (id, book_id, title, model, pinned, metadata, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    chat_id,
                    chat.book_id,
                    chat.title.as_deref().unwrap_or(""),
                    chat.model,
                    i64::from(chat.pinned),
                    chat.metadata,
                    chat.created_at,
                ],
            )?;
            // Insert chat messages in projected `(order ASC, id ASC)` sequence
            // so SQLite readback preserves deterministic thread and preview order.
            for msg_id in &chat.message_ids {
                let msg = &projection.chat_messages[msg_id];
                tx.execute(
                    "INSERT INTO chat_messages (id, chat_id, role, content, context, metadata, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                    params![
                        msg.id,
                        msg.chat_id,
                        msg.role,
                        msg.content,
                        msg.context,
                        msg.metadata,
                        msg.created_at,
                    ],
                )?;
            }
        }

        Ok(())
    })
    .expect("project m2b into temp sqlite");

    let conn = db.reader();

    let fk_violations: usize = {
        let mut stmt = conn
            .prepare("PRAGMA foreign_key_check")
            .expect("prepare fk check");
        stmt.query_map([], |_r| Ok(())).expect("run fk check").count()
    };
    assert_eq!(
        fk_violations, 0,
        "temporary SQLite projection must have zero foreign-key violations"
    );

    let mut books = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, title, author, description, genre, format, status, progress, current_cfi, created_at FROM books ORDER BY id ASC")
            .expect("prepare books query");
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ProjectedM2bBookRow {
                        title: r.get(1)?,
                        author: r.get(2)?,
                        description: r.get(3)?,
                        genre: r.get(4)?,
                        format: r.get(5)?,
                        status: r.get(6)?,
                        progress: r.get(7)?,
                        locator: r.get(8)?,
                        created_at: r.get(9)?,
                    },
                ))
            })
            .expect("query books");
        for row in rows {
            let (id, data) = row.expect("read book row");
            books.insert(id, data);
        }
    }

    let mut highlights = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, book_id, cfi_range, color, note, text_content FROM highlights ORDER BY id ASC")
            .expect("prepare highlights query");
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ProjectedHighlightRow {
                        book_id: r.get(1)?,
                        cfi_range: r.get(2)?,
                        color: r.get(3)?,
                        note: r.get(4)?,
                        text_content: r.get(5)?,
                    },
                ))
            })
            .expect("query highlights");
        for row in rows {
            let (id, data) = row.expect("read highlight row");
            highlights.insert(id, data);
        }
    }

    let mut bookmarks = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, book_id, cfi, label, created_at FROM bookmarks ORDER BY id ASC")
            .expect("prepare bookmarks query");
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ProjectedBookmarkRow {
                        book_id: r.get(1)?,
                        cfi: r.get(2)?,
                        label: r.get(3)?,
                        created_at: r.get(4)?,
                    },
                ))
            })
            .expect("query bookmarks");
        for row in rows {
            let (id, data) = row.expect("read bookmark row");
            bookmarks.insert(id, data);
        }
    }

    let mut vocab_words = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, book_id, word, definition, context_sentence, context_explanation, cfi, mastery, review_count, next_review_at, created_at FROM vocab_words ORDER BY id ASC")
            .expect("prepare vocab query");
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ProjectedVocabRow {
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
                    },
                ))
            })
            .expect("query vocab");
        for row in rows {
            let (id, data) = row.expect("read vocab row");
            vocab_words.insert(id, data);
        }
    }

    let collections = {
        let mut stmt = conn
            .prepare("SELECT id, name, sort_order, created_at FROM collections ORDER BY sort_order ASC, created_at ASC, id ASC")
            .expect("prepare collections query");
        stmt.query_map([], |r| {
            Ok(ProjectedCollectionRow {
                id: r.get(0)?,
                name: r.get(1)?,
                sort_order: r.get(2)?,
                created_at: r.get(3)?,
            })
        })
        .expect("query collections")
        .map(|r| r.expect("read collection row"))
        .collect()
    };

    let collection_memberships = {
        let mut stmt = conn
            .prepare("SELECT collection_id, book_id FROM collection_books ORDER BY collection_id ASC, book_id ASC")
            .expect("prepare memberships query");
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .expect("query memberships")
            .map(|r| r.expect("read membership row"))
            .collect()
    };

    struct ChatRowHeader {
        id: String,
        book_id: String,
        title: String,
        model: Option<String>,
        pinned: bool,
        metadata: Option<String>,
        created_at: i64,
    }

    let mut chats = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, book_id, title, model, pinned, metadata, created_at FROM chats ORDER BY id ASC")
            .expect("prepare chats query");
        let chat_rows: Vec<ChatRowHeader> = stmt
            .query_map([], |r| {
                Ok(ChatRowHeader {
                    id: r.get(0)?,
                    book_id: r.get(1)?,
                    title: r.get(2)?,
                    model: r.get(3)?,
                    pinned: r.get::<_, i64>(4)? != 0,
                    metadata: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })
            .expect("query chats")
            .map(|r| r.expect("read chat row"))
            .collect();

        for row in chat_rows {
            let mut msg_stmt = conn
                .prepare("SELECT id, content FROM chat_messages WHERE chat_id = ?1 ORDER BY rowid ASC")
                .expect("prepare chat messages query");
            let msgs: Vec<(String, String)> = msg_stmt
                .query_map(params![row.id], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query chat messages")
                .map(|r| r.expect("read chat message row"))
                .collect();
            let last_message = msgs.last().map(|(_, content)| content.clone());
            let ordered_message_ids = msgs.into_iter().map(|(mid, _)| mid).collect();
            chats.insert(
                row.id,
                ProjectedChatRow {
                    book_id: row.book_id,
                    title: row.title,
                    model: row.model,
                    pinned: row.pinned,
                    metadata: row.metadata,
                    created_at: row.created_at,
                    ordered_message_ids,
                    last_message,
                },
            );
        }
    }

    M2bSqliteSnapshot {
        books,
        highlights,
        bookmarks,
        vocab_words,
        collections,
        collection_memberships,
        chats,
    }
}

// -----------------------------------------------------------------------------
// Initial history & M2b lifecycle validation
// -----------------------------------------------------------------------------

fn assert_m2b_non_empty_lifecycles(fixture_id: &str, label: &str, state: &ReplicaState) {
    for (id, rec) in &state.books {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} book {id} must have a non-empty lifecycle"
        );
    }
    for (id, rec) in &state.highlights {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} highlight {id} must have a non-empty lifecycle"
        );
    }
    for (id, rec) in &state.bookmarks {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} bookmark {id} must have a non-empty lifecycle"
        );
    }
    for (id, rec) in &state.vocab_words {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} vocab_word {id} must have a non-empty lifecycle"
        );
    }
    for (id, rec) in &state.collections {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} collection {id} must have a non-empty lifecycle"
        );
    }
    for (id, rec) in &state.chats {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} chat {id} must have a non-empty lifecycle"
        );
    }
    for (id, rec) in &state.chat_messages {
        assert!(
            !rec.lifecycle.is_empty(),
            "fixture {fixture_id} {label} chat_message {id} must have a non-empty lifecycle"
        );
    }
}

/// Verify that initial fixture histories remain strictly field-specific:
/// every initial authoring pair belongs to at most one field, no field's
/// `supersedes` vector (or `Deleted.covered_fields` entry) references an
/// authoring pair assigned to a different field, and each non-empty replica's
/// `starting_counter` is at least the highest counter already used by its
/// writer in `initial_state`.
fn assert_field_specific_initial_history(
    fixture_id: &str,
    replicas: &BTreeMap<String, ReplicaSpec>,
    initial_state: &ReplicaState,
) {
    struct InitialHistoryChecker<'a> {
        fixture_id: &'a str,
        owners: BTreeMap<AuthoringPair, String>,
        field_refs: Vec<(String, Vec<(WriterId, u64)>)>,
        max_writer_counter: BTreeMap<WriterId, u64>,
    }

    impl<'a> InitialHistoryChecker<'a> {
        fn record_field(
            &mut self,
            field_key: String,
            authors: Vec<AuthoringPair>,
            sups: Vec<(WriterId, u64)>,
        ) {
            for pair in authors {
                if let Some(prev) = self.owners.insert(pair, field_key.clone()) {
                    panic!(
                        "fixture {} assigns authoring pair {pair} to both {prev} and {field_key}",
                        self.fixture_id
                    );
                }
                let slot = self.max_writer_counter.entry(pair.writer).or_insert(0);
                *slot = (*slot).max(pair.counter);
            }
            for &(writer, counter) in &sups {
                let slot = self.max_writer_counter.entry(writer).or_insert(0);
                *slot = (*slot).max(counter);
            }
            self.field_refs.push((field_key, sups));
        }

        fn record_covered(
            &mut self,
            entity_prefix: &str,
            lifecycle: &super::FieldRegister<LifecycleState>,
            reading_state_book_id: Option<&str>,
        ) {
            for candidate in lifecycle.candidates() {
                for (field, vv) in candidate.value.carried_fields() {
                    if field == "reviews" {
                        continue;
                    }
                    let target_key = if field == "reading_state" {
                        let bid = reading_state_book_id
                            .expect("reading_state covered_fields only valid on books");
                        format!("reading_state:{bid}")
                    } else {
                        format!("{entity_prefix}:{field}")
                    };
                    let pairs: Vec<(WriterId, u64)> =
                        vv.entries().iter().map(|(&w, &n)| (w, n)).collect();
                    for &(writer, counter) in &pairs {
                        let slot = self.max_writer_counter.entry(writer).or_insert(0);
                        *slot = (*slot).max(counter);
                    }
                    self.field_refs.push((target_key, pairs));
                }
            }
        }
    }

    let mut checker = InitialHistoryChecker {
        fixture_id,
        owners: BTreeMap::new(),
        field_refs: Vec::new(),
        max_writer_counter: BTreeMap::new(),
    };

    macro_rules! rec_reg {
        ($key:expr, $reg:expr) => {{
            let authors = $reg.candidates().iter().map(|c| c.author).collect();
            let sups = $reg
                .candidates()
                .iter()
                .flat_map(|c| c.supersedes.entries().iter().map(|(&w, &n)| (w, n)))
                .collect();
            checker.record_field($key, authors, sups);
        }};
    }

    for (book_id, book) in &initial_state.books {
        let prefix = format!("book:{book_id}");
        rec_reg!(format!("{prefix}:lifecycle"), book.lifecycle);
        rec_reg!(format!("{prefix}:title"), book.title);
        rec_reg!(format!("{prefix}:author"), book.author);
        rec_reg!(format!("{prefix}:description"), book.description);
        rec_reg!(format!("{prefix}:genre"), book.genre);
        checker.record_covered(&prefix, &book.lifecycle, Some(book_id));
    }

    for (book_id, rs) in &initial_state.reading_states {
        rec_reg!(format!("reading_state:{book_id}"), rs.position);
    }

    for (hl_id, hl) in &initial_state.highlights {
        let prefix = format!("highlight:{hl_id}");
        rec_reg!(format!("{prefix}:lifecycle"), hl.lifecycle);
        rec_reg!(format!("{prefix}:color"), hl.color);
        rec_reg!(format!("{prefix}:note"), hl.note);
        checker.record_covered(&prefix, &hl.lifecycle, None);
    }

    for (bm_id, bm) in &initial_state.bookmarks {
        let prefix = format!("bookmark:{bm_id}");
        rec_reg!(format!("{prefix}:lifecycle"), bm.lifecycle);
        rec_reg!(format!("{prefix}:label"), bm.label);
        checker.record_covered(&prefix, &bm.lifecycle, None);
    }

    for (vw_id, vw) in &initial_state.vocab_words {
        let prefix = format!("vocab:{vw_id}");
        rec_reg!(format!("{prefix}:lifecycle"), vw.lifecycle);
        rec_reg!(format!("{prefix}:schedule"), vw.schedule);
        checker.record_covered(&prefix, &vw.lifecycle, None);
    }

    for (col_id, col) in &initial_state.collections {
        let prefix = format!("collection:{col_id}");
        rec_reg!(format!("{prefix}:lifecycle"), col.lifecycle);
        rec_reg!(format!("{prefix}:name"), col.name);
        rec_reg!(format!("{prefix}:sort_order"), col.sort_order);
        checker.record_covered(&prefix, &col.lifecycle, None);
    }

    for (col_id, books) in &initial_state.collection_memberships {
        for (book_id, mem) in books {
            rec_reg!(format!("collection_membership:{col_id}:{book_id}"), mem.state);
        }
    }

    for (chat_id, chat) in &initial_state.chats {
        let prefix = format!("chat:{chat_id}");
        rec_reg!(format!("{prefix}:lifecycle"), chat.lifecycle);
        rec_reg!(format!("{prefix}:title"), chat.title);
        rec_reg!(format!("{prefix}:pinned"), chat.pinned);
        checker.record_covered(&prefix, &chat.lifecycle, None);
    }

    for (msg_id, msg) in &initial_state.chat_messages {
        let prefix = format!("chat_message:{msg_id}");
        rec_reg!(format!("{prefix}:lifecycle"), msg.lifecycle);
        checker.record_covered(&prefix, &msg.lifecycle, None);
    }

    for (field_key, sups) in checker.field_refs {
        for (writer, counter) in sups {
            let pair = AuthoringPair::new(writer, counter).expect("normalized non-zero counter");
            if let Some(owner) = checker.owners.get(&pair) {
                assert_eq!(
                    owner, &field_key,
                    "fixture {fixture_id} initial history for {field_key} references {pair}, which belongs to {owner}"
                );
            }
        }
    }

    for (name, spec) in replicas {
        if let Some(&used_max) = checker.max_writer_counter.get(&spec.writer_id) {
            assert!(
                spec.starting_counter >= used_max,
                "fixture {fixture_id} replica {name} starting_counter {} is below initial counter {used_max}",
                spec.starting_counter
            );
        }
    }
}

/// Execute a versioned M2a or M2b fixture across all declared delivery orders,
/// reversed orders, duplicate deliveries, repeated passes, pairwise replica
/// convergence, late-joining empty replica convergence, and temporary SQLite
/// readback.
pub fn verify_fixture(fixture: &MergeFixture) {
    assert!(
        fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2A
            || fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2B,
        "fixture {} schema version mismatch",
        fixture.id
    );
    assert!(
        !fixture.delivery_orders.is_empty(),
        "fixture {} must define at least one delivery order",
        fixture.id
    );

    let mut normalized_initial = fixture.initial_state.clone();
    normalized_initial
        .normalize()
        .expect("initial_state must be valid");
    assert_eq!(
        fixture.initial_state, normalized_initial,
        "fixture {} initial_state should already be normalized",
        fixture.id
    );
    assert_field_specific_initial_history(&fixture.id, &fixture.replicas, &fixture.initial_state);

    let mut normalized_expected = fixture.expected.state.clone();
    normalized_expected
        .normalize()
        .expect("expected.state must be valid");
    assert_eq!(
        fixture.expected.state, normalized_expected,
        "fixture {} expected.state should already be normalized",
        fixture.id
    );
    if fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2B {
        assert_m2b_non_empty_lifecycles(&fixture.id, "initial_state", &fixture.initial_state);
        assert_m2b_non_empty_lifecycles(&fixture.id, "expected.state", &fixture.expected.state);
    }
    assert_eq!(
        project_for_schema(fixture.schema_version, &fixture.expected.state),
        fixture.expected.projected,
        "fixture {} expected.projected must match projected expected.state",
        fixture.id
    );

    let mut replicas: BTreeMap<String, Replica> = fixture
        .replicas
        .iter()
        .map(|(name, spec)| {
            let starting_state = if spec.starts_empty {
                ReplicaState::new()
            } else {
                fixture.initial_state.clone()
            };
            let replica = Replica::new(spec.writer_id, spec.starting_counter, starting_state)
                .expect("create replica");
            (name.clone(), replica)
        })
        .collect();

    for edit in &fixture.edits {
        apply_edit(&mut replicas, edit).unwrap_or_else(|err| {
            panic!("fixture {} edit {:?} failed: {err}", fixture.id, edit)
        });
    }

    let actual_counters: BTreeMap<String, u64> = replicas
        .iter()
        .map(|(name, replica)| (name.clone(), replica.counter()))
        .collect();
    assert_eq!(
        actual_counters, fixture.expected.replica_counters,
        "fixture {} replica counters mismatch",
        fixture.id
    );

    let expected_state_json =
        serde_json::to_value(&fixture.expected.state).expect("serialize expected state");
    let expected_projected_json =
        serde_json::to_value(&fixture.expected.projected).expect("serialize expected projection");

    let expected_m2a_sqlite = (fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2A).then(|| {
        M2aSqliteSnapshot {
            books: fixture
                .expected
                .projected
                .reading_states
                .iter()
                .filter_map(|(book_id, rs)| {
                    rs.projected.as_ref().map(|pos| {
                        (
                            book_id.clone(),
                            ProjectedM2aBookRow {
                                status: pos.status.as_str().to_string(),
                                progress: i32::from(pos.progress),
                                locator: pos.locator.clone(),
                            },
                        )
                    })
                })
                .collect(),
            highlights: fixture
                .expected
                .projected
                .highlights
                .iter()
                .map(|(hl_id, hl)| {
                    (
                        hl_id.clone(),
                        (
                            hl.color.clone().unwrap_or_else(|| "yellow".to_string()),
                            hl.note.clone(),
                        ),
                    )
                })
                .collect(),
        }
    });

    let expected_m2b_sqlite = (fixture.schema_version == FIXTURE_SCHEMA_VERSION_M2B)
        .then(|| expected_m2b_sqlite_snapshot(&fixture.expected.state, &fixture.expected.projected));

    let delivered_set: BTreeSet<String> = fixture.delivery_orders[0].iter().cloned().collect();
    for order in &fixture.delivery_orders {
        let this_set: BTreeSet<String> = order.iter().cloned().collect();
        assert_eq!(
            this_set, delivered_set,
            "fixture {} delivery order {:?} has a different replica set than {:?}",
            fixture.id, order, fixture.delivery_orders[0]
        );
    }

    for order in &fixture.delivery_orders {
        // 1. Fresh temporary receiver applying this delivery order AND its reverse.
        for (rev_label, seq) in [
            ("forward", order.clone()),
            ("reversed", order.iter().rev().cloned().collect::<Vec<_>>()),
        ] {
            let mut receiver = fixture.initial_state.clone();
            for name in &seq {
                let incoming = replicas
                    .get(name)
                    .unwrap_or_else(|| {
                        panic!("fixture {} unknown delivery replica {name}", fixture.id)
                    })
                    .state();
                receiver.merge_into(incoming).expect("merge delivery");
            }

            assert_eq!(
                receiver, fixture.expected.state,
                "fixture {} state mismatch for {rev_label} delivery order {:?}",
                fixture.id, seq
            );
            assert_eq!(
                serde_json::to_value(&receiver).expect("serialize receiver"),
                expected_state_json,
                "fixture {} normalized JSON mismatch for {rev_label} delivery order {:?}",
                fixture.id, seq
            );
            let projected = project_for_schema(fixture.schema_version, &receiver);
            assert_eq!(
                projected, fixture.expected.projected,
                "fixture {} projection mismatch for {rev_label} delivery order {:?}",
                fixture.id, seq
            );
            assert_eq!(
                serde_json::to_value(&projected).expect("serialize projection"),
                expected_projected_json,
                "fixture {} projected JSON mismatch for {rev_label} delivery order {:?}",
                fixture.id, seq
            );

            // 2. Second pass in both forward and reversed order must make no changes.
            for name in &seq {
                let incoming = replicas[name].state();
                let changed = receiver.merge_into(incoming).expect("repeat merge");
                assert!(
                    !changed,
                    "fixture {} second pass unexpectedly changed state for {name} ({rev_label})",
                    fixture.id
                );
            }
            for name in seq.iter().rev() {
                let incoming = replicas[name].state();
                let changed = receiver.merge_into(incoming).expect("reverse repeat merge");
                assert!(
                    !changed,
                    "fixture {} reversed second pass unexpectedly changed state for {name} ({rev_label})",
                    fixture.id
                );
            }
            assert_eq!(receiver, fixture.expected.state);

            // 3. Duplicate-input delivery (every source delivered twice, then reversed).
            let mut dup_receiver = fixture.initial_state.clone();
            for name in &seq {
                let incoming = replicas[name].state();
                dup_receiver.merge_into(incoming).expect("first delivery");
                let dup_changed = dup_receiver
                    .merge_into(incoming)
                    .expect("duplicate delivery");
                assert!(
                    !dup_changed,
                    "fixture {} immediate duplicate of {name} unexpectedly changed state",
                    fixture.id
                );
            }
            for name in seq.iter().rev() {
                let incoming = replicas[name].state();
                let dup_changed = dup_receiver
                    .merge_into(incoming)
                    .expect("reversed duplicate delivery");
                assert!(
                    !dup_changed,
                    "fixture {} trailing reversed duplicate of {name} unexpectedly changed state",
                    fixture.id
                );
            }
            assert_eq!(dup_receiver, fixture.expected.state);
            assert_eq!(
                project_for_schema(fixture.schema_version, &dup_receiver),
                fixture.expected.projected
            );

            // 4. Temporary SQLite readback convergence.
            if let Some(expected_sqlite) = &expected_m2a_sqlite {
                let sqlite_rows = project_m2a_into_temp_sqlite(&receiver, &projected);
                assert_eq!(
                    &sqlite_rows, expected_sqlite,
                    "fixture {} M2a SQLite projection mismatch ({rev_label} {:?})",
                    fixture.id, seq
                );
            }
            if let Some(expected_sqlite) = &expected_m2b_sqlite {
                let sqlite_rows = project_m2b_into_temp_sqlite(&receiver, &projected);
                assert_eq!(
                    &sqlite_rows, expected_sqlite,
                    "fixture {} M2b SQLite projection mismatch ({rev_label} {:?})",
                    fixture.id, seq
                );
            }
        }
    }

    // 5. Participating delivered replicas converging with each other from
    //    unmodified pre-sync snapshots in both forward and reverse order must
    //    all reach identical expected state, and a second full sync pass must
    //    be a no-op.
    let delivered_names: Vec<String> = delivered_set.iter().cloned().collect();
    for reverse in [false, true] {
        let mut peers: BTreeMap<String, Replica> = delivered_names
            .iter()
            .map(|name| (name.clone(), replicas[name].clone()))
            .collect();
        let peer_order: Vec<String> = if reverse {
            delivered_names.iter().rev().cloned().collect()
        } else {
            delivered_names.clone()
        };

        for target in &delivered_names {
            for source in &peer_order {
                if source == target {
                    continue;
                }
                let incoming = replicas[source].state();
                peers
                    .get_mut(target)
                    .unwrap()
                    .merge_from(incoming)
                    .expect("peer merge");
            }
        }

        for (name, peer) in &peers {
            assert_eq!(
                peer.state(),
                &fixture.expected.state,
                "fixture {} peer {name} failed to converge (reverse={reverse})",
                fixture.id
            );
            assert_eq!(
                project_for_schema(fixture.schema_version, peer.state()),
                fixture.expected.projected,
                "fixture {} peer {name} projection failed to converge (reverse={reverse})",
                fixture.id
            );
        }

        for target in &delivered_names {
            for source in &peer_order {
                let incoming = peers[source].state().clone();
                let changed = peers
                    .get_mut(target)
                    .unwrap()
                    .merge_from(&incoming)
                    .expect("second pass peer merge");
                assert!(
                    !changed,
                    "fixture {} second full pass changed peer {target} from {source}",
                    fixture.id
                );
            }
        }
    }

    // 6. Late-joining brand-new empty replica converging from delivered
    //    snapshots (forward, reversed, and single converged snapshot) plus
    //    idempotent second pass and temporary SQLite readback.
    let late_writer = WriterId::parse("ffffffff-0000-4000-8000-0000000000ff").unwrap();
    let has_seeded_peer = delivered_names
        .iter()
        .any(|name| !fixture.replicas[name].starts_empty);
    if has_seeded_peer || fixture.initial_state == ReplicaState::new() {
        for reverse in [false, true] {
            let mut late_joiner =
                Replica::new(late_writer, 0, ReplicaState::new()).expect("create late joiner");
            let peer_order: Vec<&String> = if reverse {
                delivered_names.iter().rev().collect()
            } else {
                delivered_names.iter().collect()
            };
            for source in &peer_order {
                late_joiner
                    .merge_from(replicas[*source].state())
                    .expect("late join merge");
            }
            assert_eq!(
                late_joiner.state(),
                &fixture.expected.state,
                "fixture {} late-joining empty replica failed to converge (reverse={reverse})",
                fixture.id
            );
            let late_projected = project_for_schema(fixture.schema_version, late_joiner.state());
            assert_eq!(
                late_projected, fixture.expected.projected,
                "fixture {} late-joining projection mismatch (reverse={reverse})",
                fixture.id
            );
            for source in &peer_order {
                let changed = late_joiner
                    .merge_from(replicas[*source].state())
                    .expect("late join repeat merge");
                assert!(
                    !changed,
                    "fixture {} late-joining repeat pass changed state for {source}",
                    fixture.id
                );
            }
            if let Some(expected_sqlite) = &expected_m2b_sqlite {
                let sqlite_rows = project_m2b_into_temp_sqlite(late_joiner.state(), &late_projected);
                assert_eq!(
                    &sqlite_rows, expected_sqlite,
                    "fixture {} late-joining SQLite readback mismatch (reverse={reverse})",
                    fixture.id
                );
            }
        }

        // Single converged snapshot into empty replica + idempotent replay.
        let mut from_converged =
            Replica::new(late_writer, 0, ReplicaState::new()).expect("create late joiner");
        from_converged
            .merge_from(&fixture.expected.state)
            .expect("merge converged snapshot");
        assert_eq!(from_converged.state(), &fixture.expected.state);
        assert!(
            !from_converged
                .merge_from(&fixture.expected.state)
                .expect("repeat converged snapshot"),
            "fixture {} re-applying converged snapshot to late joiner must be a no-op",
            fixture.id
        );
    }
}
