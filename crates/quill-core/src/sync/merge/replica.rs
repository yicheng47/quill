use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::highlight::{HighlightProjection, HighlightRecord};
use super::reading_state::{
    ReadingPosition, ReadingSession, ReadingStateProjection, ReadingStateRecord,
};
use super::version::{AuthoringPair, MergeError, MergeResult, WriterId};

/// Complete normalized sync state for M2a entities (reading states and
/// highlights), preserving all surviving candidates and causal histories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaState {
    #[serde(default)]
    pub reading_states: BTreeMap<String, ReadingStateRecord>,
    #[serde(default)]
    pub highlights: BTreeMap<String, HighlightRecord>,
}

/// Deterministic visible projection derived from a `ReplicaState`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaProjection {
    #[serde(default)]
    pub reading_states: BTreeMap<String, ReadingStateProjection>,
    #[serde(default)]
    pub highlights: BTreeMap<String, HighlightProjection>,
}

impl ReplicaState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn validate(&self) -> MergeResult<()> {
        for (book_id, record) in &self.reading_states {
            if record.book_id != *book_id {
                return Err(MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.clone(),
                });
            }
            record.validate()?;
        }
        for (highlight_id, record) in &self.highlights {
            if record.id != *highlight_id {
                return Err(MergeError::HighlightAnchorMismatch {
                    id: highlight_id.clone(),
                });
            }
            record.validate()?;
        }
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.validate()?;
        for record in self.reading_states.values_mut() {
            record.normalize()?;
        }
        for record in self.highlights.values_mut() {
            record.normalize()?;
        }
        Ok(())
    }

    /// Merge another replica's state into `self`.
    ///
    /// Returns `Ok(true)` iff any reading state or highlight changed.
    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        other.validate()?;
        self.normalize()?;

        let mut changed = false;

        for (book_id, incoming) in &other.reading_states {
            if let Some(existing) = self.reading_states.get_mut(book_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                self.reading_states.insert(book_id.clone(), inserted);
                changed = true;
            }
        }

        for (highlight_id, incoming) in &other.highlights {
            if let Some(existing) = self.highlights.get_mut(highlight_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                self.highlights.insert(highlight_id.clone(), inserted);
                changed = true;
            }
        }

        Ok(changed)
    }

    pub fn merged(&self, other: &Self) -> MergeResult<Self> {
        let mut out = self.clone();
        out.merge_into(other)?;
        Ok(out)
    }

    pub fn project(&self) -> ReplicaProjection {
        let reading_states = self
            .reading_states
            .iter()
            .map(|(book_id, record)| (book_id.clone(), record.project()))
            .collect();
        let highlights = self
            .highlights
            .iter()
            .map(|(highlight_id, record)| (highlight_id.clone(), record.project()))
            .collect();
        ReplicaProjection {
            reading_states,
            highlights,
        }
    }
}

/// Stateful offline replica with a fixed writer UUID, monotonic edit counter,
/// and optional in-memory open reading sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replica {
    writer_id: WriterId,
    counter: u64,
    state: ReplicaState,
    open_sessions: BTreeMap<String, ReadingSession>,
}

impl Replica {
    pub fn new(
        writer_id: WriterId,
        starting_counter: u64,
        mut state: ReplicaState,
    ) -> MergeResult<Self> {
        state.normalize()?;
        Ok(Self {
            writer_id,
            counter: starting_counter,
            state,
            open_sessions: BTreeMap::new(),
        })
    }

    pub fn writer_id(&self) -> WriterId {
        self.writer_id
    }

    pub fn counter(&self) -> u64 {
        self.counter
    }

    pub fn state(&self) -> &ReplicaState {
        &self.state
    }

    pub fn open_session(&self, book_id: &str) -> Option<&ReadingSession> {
        self.open_sessions.get(book_id)
    }

    pub fn close_book(&mut self, book_id: &str) -> bool {
        self.open_sessions.remove(book_id).is_some()
    }

    pub fn project(&self) -> ReplicaProjection {
        self.state.project()
    }

    /// Merge remote state into this replica without jumping any open reader
    /// session.
    pub fn merge_from(&mut self, incoming: &ReplicaState) -> MergeResult<bool> {
        self.state.merge_into(incoming)
    }

    fn peek_next_author(&self) -> MergeResult<AuthoringPair> {
        AuthoringPair::new(self.writer_id, self.counter + 1)
    }

    fn single_visible_reading_position(
        record: &ReadingStateRecord,
    ) -> MergeResult<Option<ReadingPosition>> {
        let groups = record.position.grouped_values();
        match groups.len() {
            0 => Ok(None),
            1 => Ok(Some(groups[0].value.clone())),
            _ => Err(MergeError::UnresolvedConflict {
                entity_id: record.book_id.clone(),
                field: "reading_state",
            }),
        }
    }

    pub fn mark_finished(&mut self, book_id: &str) -> MergeResult<bool> {
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record)?
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            current.mark_finished()
        };

        let Some(next) = next else {
            return Ok(false);
        };
        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record.position.author_superseding_all(author, next)?;
        self.counter = author.counter;
        if let Some(session) = self.open_sessions.get_mut(book_id) {
            *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        }
        Ok(true)
    }

    pub fn mark_unread(&mut self, book_id: &str) -> MergeResult<bool> {
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record)?
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            current.mark_unread()
        };

        let Some(next) = next else {
            return Ok(false);
        };
        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record.position.author_superseding_all(author, next)?;
        self.counter = author.counter;
        if let Some(session) = self.open_sessions.get_mut(book_id) {
            *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        }
        Ok(true)
    }

    pub fn mark_reading(&mut self, book_id: &str) -> MergeResult<bool> {
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record)?
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            current.mark_reading()
        };

        let Some(next) = next else {
            return Ok(false);
        };
        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record.position.author_superseding_all(author, next)?;
        self.counter = author.counter;
        if let Some(session) = self.open_sessions.get_mut(book_id) {
            *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        }
        Ok(true)
    }

    /// Open a book on this replica, capturing its in-memory reading session
    /// snapshot and preserving the `Unread -> Reading` transition.
    ///
    /// Opening an already-open book keeps its existing session intact without
    /// jumping to remote changes.
    pub fn open_book(&mut self, book_id: &str) -> MergeResult<bool> {
        if self.open_sessions.contains_key(book_id) {
            return Ok(false);
        }

        let (current, basis, next) = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record)?
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let basis = record.position.candidates().to_vec();
            let next = current.open();
            (current, basis, next)
        };

        if let Some(next) = next {
            let author = self.peek_next_author()?;
            let record = self
                .state
                .reading_states
                .get_mut(book_id)
                .expect("checked above");
            let candidate = record.position.author_superseding_all(author, next)?;
            self.counter = author.counter;
            self.open_sessions.insert(
                book_id.to_string(),
                ReadingSession::new(candidate.value.clone(), vec![candidate])?,
            );
            Ok(true)
        } else {
            self.open_sessions
                .insert(book_id.to_string(), ReadingSession::new(current, basis)?);
            Ok(false)
        }
    }

    /// Relocate a book's reading position using an explicit saved
    /// `ReadingSession`, advancing only the session's own causal lineage even
    /// if the session's initial candidate has already been pruned from the
    /// merged register by a remote edit.
    pub fn relocate_from_session(
        &mut self,
        book_id: &str,
        progress: u8,
        locator: Option<String>,
        session: &mut ReadingSession,
    ) -> MergeResult<bool> {
        session.validate()?;
        if !self.state.reading_states.contains_key(book_id) {
            return Err(MergeError::MissingEntity {
                kind: "reading_state",
                id: book_id.to_string(),
            });
        }

        let Some(next) = session.position.relocate(progress, locator)? else {
            return Ok(false);
        };

        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record
            .position
            .author_from_candidates(author, next, &session.basis)?;
        self.counter = author.counter;
        *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        Ok(true)
    }

    /// Relocate a book's reading position.
    ///
    /// When the book has an open reading session on this replica, page turns
    /// advance ONLY that session's saved causal basis (including after a remote
    /// edit has pruned the opened candidate). Without an open session, requires
    /// a single visible position so unresolved conflicts cannot be overwritten
    /// implicitly.
    pub fn relocate_reading_state(
        &mut self,
        book_id: &str,
        progress: u8,
        locator: Option<String>,
    ) -> MergeResult<bool> {
        if let Some(mut session) = self.open_sessions.remove(book_id) {
            let result = self.relocate_from_session(book_id, progress, locator, &mut session);
            self.open_sessions.insert(book_id.to_string(), session);
            return result;
        }

        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record)?
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            current.relocate(progress, locator)?
        };

        let Some(next) = next else {
            return Ok(false);
        };
        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        record.position.author_superseding_all(author, next)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn reread_reading_state(
        &mut self,
        book_id: &str,
        progress: u8,
        locator: Option<String>,
    ) -> MergeResult<bool> {
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record)?
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            current.reread(progress, locator)?
        };

        let Some(next) = next else {
            return Ok(false);
        };
        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record.position.author_superseding_all(author, next)?;
        self.counter = author.counter;
        if let Some(session) = self.open_sessions.get_mut(book_id) {
            *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        }
        Ok(true)
    }

    /// Explicitly resolve divergent reading positions to a chosen complete
    /// tuple, superseding ONLY the `shown_authors` that were presented to the
    /// reader.
    ///
    /// Any unseen concurrent candidate that arrived before or after submission
    /// survives untouched. If any shown candidate is no longer present in the
    /// register (stale choice), returns `MissingBaseCandidate` so the caller
    /// can refresh before retrying.
    pub fn resolve_reading_state(
        &mut self,
        book_id: &str,
        position: ReadingPosition,
        shown_authors: &[AuthoringPair],
    ) -> MergeResult<bool> {
        position.validate()?;
        let should_emit = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let candidates = record.position.candidates();
            if !candidates.is_empty() && shown_authors.is_empty() {
                return Err(MergeError::EmptyResolutionBasis {
                    entity_id: book_id.to_string(),
                    field: "reading_state",
                });
            }
            for pair in shown_authors {
                if !candidates.iter().any(|c| c.author == *pair) {
                    return Err(MergeError::MissingBaseCandidate {
                        entity_id: book_id.to_string(),
                        author: *pair,
                    });
                }
            }
            !(candidates.len() == 1
                && shown_authors.iter().all(|pair| *pair == candidates[0].author)
                && candidates[0].value == position)
        };

        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record
            .position
            .author_based_on(book_id, author, position, shown_authors)?;
        self.counter = author.counter;
        if let Some(session) = self.open_sessions.get_mut(book_id) {
            *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        }
        Ok(true)
    }

    pub fn set_highlight_color(
        &mut self,
        highlight_id: &str,
        color: String,
    ) -> MergeResult<bool> {
        let should_emit = {
            let record = self
                .state
                .highlights
                .get(highlight_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "highlight",
                    id: highlight_id.to_string(),
                })?;
            let groups = record.color.grouped_values();
            !(groups.len() == 1 && groups[0].value == color)
        };

        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .highlights
            .get_mut(highlight_id)
            .expect("checked above");
        record.color.author_superseding_all(author, color)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn set_highlight_note(
        &mut self,
        highlight_id: &str,
        note: Option<String>,
    ) -> MergeResult<bool> {
        let should_emit = {
            let record = self
                .state
                .highlights
                .get(highlight_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "highlight",
                    id: highlight_id.to_string(),
                })?;
            let groups = record.note.grouped_values();
            match groups.len() {
                0 => note.is_some(),
                1 => groups[0].value != note,
                _ => {
                    return Err(MergeError::UnresolvedConflict {
                        entity_id: highlight_id.to_string(),
                        field: "highlight.note",
                    });
                }
            }
        };

        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .highlights
            .get_mut(highlight_id)
            .expect("checked above");
        record.note.author_superseding_all(author, note)?;
        self.counter = author.counter;
        Ok(true)
    }

    /// Explicitly resolve competing highlight notes to a chosen note text,
    /// superseding ONLY the `shown_authors` presented to the reader.
    ///
    /// Any unseen concurrent note edit delivered before or after submission
    /// survives untouched. If any shown candidate is no longer present in the
    /// register (stale choice), returns `MissingBaseCandidate` so the caller
    /// can refresh before retrying.
    pub fn resolve_highlight_note(
        &mut self,
        highlight_id: &str,
        note: Option<String>,
        shown_authors: &[AuthoringPair],
    ) -> MergeResult<bool> {
        let should_emit = {
            let record = self
                .state
                .highlights
                .get(highlight_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "highlight",
                    id: highlight_id.to_string(),
                })?;
            let candidates = record.note.candidates();
            if !candidates.is_empty() && shown_authors.is_empty() {
                return Err(MergeError::EmptyResolutionBasis {
                    entity_id: highlight_id.to_string(),
                    field: "highlight.note",
                });
            }
            for pair in shown_authors {
                if !candidates.iter().any(|c| c.author == *pair) {
                    return Err(MergeError::MissingBaseCandidate {
                        entity_id: highlight_id.to_string(),
                        author: *pair,
                    });
                }
            }
            !(candidates.len() == 1
                && shown_authors.iter().all(|pair| *pair == candidates[0].author)
                && candidates[0].value == note)
        };

        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .highlights
            .get_mut(highlight_id)
            .expect("checked above");
        record
            .note
            .author_based_on(highlight_id, author, note, shown_authors)?;
        self.counter = author.counter;
        Ok(true)
    }
}
