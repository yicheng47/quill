use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::book::{BookFormat, BookProjection, BookRecord, ContentRef};
use super::bookmark::{BookmarkProjection, BookmarkRecord};
use super::chat::{ChatMessageProjection, ChatMessageRecord, ChatProjection, ChatRecord};
use super::collection::{
    CollectionMembershipProjection, CollectionMembershipRecord, CollectionProjection,
    CollectionRecord, MembershipState,
};
use super::highlight::{HighlightProjection, HighlightRecord};
use super::lifecycle::{
    author_keep, carried_coverage, DeletionSurvival, EntityRef, LifecycleState, UnresolvedChild,
};
use super::reading_state::{
    ReadingPosition, ReadingSession, ReadingStateProjection, ReadingStateRecord,
};
use super::version::{
    AuthoringPair, FieldCandidate, FieldRegister, MergeError, MergeResult, VersionVector, WriterId,
};
use super::vocab::{
    ReviewCounter, VocabMastery, VocabSchedule, VocabWordProjection, VocabWordRecord,
};

/// Individual syncable record domains for modeling partial/split chunk delivery
/// (for example delivering reading state or annotations before parent books).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncDomain {
    Books,
    ReadingStates,
    Highlights,
    Bookmarks,
    VocabWords,
    Collections,
    CollectionMemberships,
    Chats,
    ChatMessages,
}

/// Complete normalized sync state for all synced library entities, preserving
/// surviving candidates, causal histories, and durable deletion markers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaState {
    #[serde(default)]
    pub books: BTreeMap<String, BookRecord>,
    #[serde(default)]
    pub reading_states: BTreeMap<String, ReadingStateRecord>,
    #[serde(default)]
    pub highlights: BTreeMap<String, HighlightRecord>,
    #[serde(default)]
    pub bookmarks: BTreeMap<String, BookmarkRecord>,
    #[serde(default)]
    pub vocab_words: BTreeMap<String, VocabWordRecord>,
    #[serde(default)]
    pub collections: BTreeMap<String, CollectionRecord>,
    #[serde(default)]
    pub collection_memberships: BTreeMap<String, BTreeMap<String, CollectionMembershipRecord>>,
    #[serde(default)]
    pub chats: BTreeMap<String, ChatRecord>,
    #[serde(default)]
    pub chat_messages: BTreeMap<String, ChatMessageRecord>,
}

/// Deterministic visible projection derived from a `ReplicaState`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaProjection {
    #[serde(default)]
    pub books: BTreeMap<String, BookProjection>,
    #[serde(default)]
    pub reading_states: BTreeMap<String, ReadingStateProjection>,
    #[serde(default)]
    pub highlights: BTreeMap<String, HighlightProjection>,
    #[serde(default)]
    pub bookmarks: BTreeMap<String, BookmarkProjection>,
    #[serde(default)]
    pub vocab_words: BTreeMap<String, VocabWordProjection>,
    #[serde(default)]
    pub collections: BTreeMap<String, CollectionProjection>,
    #[serde(default)]
    pub collection_order: Vec<String>,
    #[serde(default)]
    pub collection_memberships: Vec<CollectionMembershipProjection>,
    #[serde(default)]
    pub chats: BTreeMap<String, ChatProjection>,
    #[serde(default)]
    pub chat_messages: BTreeMap<String, ChatMessageProjection>,
    #[serde(default)]
    pub content_refs: Vec<ContentRef>,
    #[serde(default)]
    pub suppressed_entities: Vec<EntityRef>,
    #[serde(default)]
    pub unresolved_children: Vec<UnresolvedChild>,
}

#[derive(Debug, Default)]
struct LivenessMap {
    alive_books: BTreeMap<String, Option<DeletionSurvival>>,
    alive_highlights: BTreeMap<String, Option<DeletionSurvival>>,
    alive_bookmarks: BTreeMap<String, Option<DeletionSurvival>>,
    alive_vocab_words: BTreeMap<String, Option<DeletionSurvival>>,
    alive_collections: BTreeMap<String, Option<DeletionSurvival>>,
    alive_chats: BTreeMap<String, Option<DeletionSurvival>>,
    alive_chat_messages: BTreeMap<String, Option<DeletionSurvival>>,
    alive_memberships: BTreeSet<(String, String)>,
    suppressed_entities: Vec<EntityRef>,
}

impl ReplicaState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn validate(&self) -> MergeResult<()> {
        for (book_id, record) in &self.books {
            if record.id != *book_id {
                return Err(MergeError::EntityAnchorMismatch {
                    kind: "book",
                    id: book_id.clone(),
                });
            }
            record.validate()?;
        }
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
        for (bookmark_id, record) in &self.bookmarks {
            if record.id != *bookmark_id {
                return Err(MergeError::EntityAnchorMismatch {
                    kind: "bookmark",
                    id: bookmark_id.clone(),
                });
            }
            record.validate()?;
        }
        for (vocab_id, record) in &self.vocab_words {
            if record.id != *vocab_id {
                return Err(MergeError::EntityAnchorMismatch {
                    kind: "vocab_word",
                    id: vocab_id.clone(),
                });
            }
            record.validate()?;
        }
        for (collection_id, record) in &self.collections {
            if record.id != *collection_id {
                return Err(MergeError::EntityAnchorMismatch {
                    kind: "collection",
                    id: collection_id.clone(),
                });
            }
            record.validate()?;
        }
        for (collection_id, books) in &self.collection_memberships {
            for (book_id, record) in books {
                if record.collection_id != *collection_id || record.book_id != *book_id {
                    return Err(MergeError::MembershipKeyMismatch {
                        collection_id: collection_id.clone(),
                        book_id: book_id.clone(),
                    });
                }
                record.validate()?;
            }
        }
        for (chat_id, record) in &self.chats {
            if record.id != *chat_id {
                return Err(MergeError::EntityAnchorMismatch {
                    kind: "chat",
                    id: chat_id.clone(),
                });
            }
            record.validate()?;
        }
        for (message_id, record) in &self.chat_messages {
            if record.id != *message_id {
                return Err(MergeError::EntityAnchorMismatch {
                    kind: "chat_message",
                    id: message_id.clone(),
                });
            }
            record.validate()?;
        }
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.validate()?;
        for record in self.books.values_mut() {
            record.normalize()?;
        }
        for record in self.reading_states.values_mut() {
            record.normalize()?;
        }
        for record in self.highlights.values_mut() {
            record.normalize()?;
        }
        for record in self.bookmarks.values_mut() {
            record.normalize()?;
        }
        for record in self.vocab_words.values_mut() {
            record.normalize()?;
        }
        for record in self.collections.values_mut() {
            record.normalize()?;
        }
        for books in self.collection_memberships.values_mut() {
            for record in books.values_mut() {
                record.normalize()?;
            }
        }
        self.collection_memberships
            .retain(|_, books| !books.is_empty());
        for record in self.chats.values_mut() {
            record.normalize()?;
        }
        for record in self.chat_messages.values_mut() {
            record.normalize()?;
        }
        Ok(())
    }

    /// Return a copy containing only the requested `domains`. Useful for
    /// modeling partial/out-of-order delivery across sync chunks without
    /// introducing implicit deletions.
    pub fn filter_domains(&self, domains: &[SyncDomain]) -> Self {
        let mut out = Self::new();
        for domain in domains {
            match domain {
                SyncDomain::Books => out.books = self.books.clone(),
                SyncDomain::ReadingStates => out.reading_states = self.reading_states.clone(),
                SyncDomain::Highlights => out.highlights = self.highlights.clone(),
                SyncDomain::Bookmarks => out.bookmarks = self.bookmarks.clone(),
                SyncDomain::VocabWords => out.vocab_words = self.vocab_words.clone(),
                SyncDomain::Collections => out.collections = self.collections.clone(),
                SyncDomain::CollectionMemberships => {
                    out.collection_memberships = self.collection_memberships.clone()
                }
                SyncDomain::Chats => out.chats = self.chats.clone(),
                SyncDomain::ChatMessages => out.chat_messages = self.chat_messages.clone(),
            }
        }
        out
    }

    /// Merge another replica's state into `self`.
    ///
    /// Missing rows in `other` never imply deletion. Merges atomically: if any
    /// record fails validation or has an anchor mismatch, `self` is left
    /// unchanged. Returns `Ok(true)` iff any normalized record changed.
    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        other.validate()?;
        let mut candidate = self.clone();
        candidate.normalize()?;

        let mut changed = false;

        for (book_id, incoming) in &other.books {
            if let Some(existing) = candidate.books.get_mut(book_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.books.insert(book_id.clone(), inserted);
                changed = true;
            }
        }

        for (book_id, incoming) in &other.reading_states {
            if let Some(existing) = candidate.reading_states.get_mut(book_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.reading_states.insert(book_id.clone(), inserted);
                changed = true;
            }
        }

        for (highlight_id, incoming) in &other.highlights {
            if let Some(existing) = candidate.highlights.get_mut(highlight_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.highlights.insert(highlight_id.clone(), inserted);
                changed = true;
            }
        }

        for (bookmark_id, incoming) in &other.bookmarks {
            if let Some(existing) = candidate.bookmarks.get_mut(bookmark_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.bookmarks.insert(bookmark_id.clone(), inserted);
                changed = true;
            }
        }

        for (vocab_id, incoming) in &other.vocab_words {
            if let Some(existing) = candidate.vocab_words.get_mut(vocab_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.vocab_words.insert(vocab_id.clone(), inserted);
                changed = true;
            }
        }

        for (collection_id, incoming) in &other.collections {
            if let Some(existing) = candidate.collections.get_mut(collection_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.collections.insert(collection_id.clone(), inserted);
                changed = true;
            }
        }

        for (collection_id, incoming_books) in &other.collection_memberships {
            if incoming_books.is_empty() {
                continue;
            }
            let target_books = candidate
                .collection_memberships
                .entry(collection_id.clone())
                .or_default();
            for (book_id, incoming) in incoming_books {
                if let Some(existing) = target_books.get_mut(book_id) {
                    if existing.merge_into(incoming)? {
                        changed = true;
                    }
                } else {
                    let mut inserted = incoming.clone();
                    inserted.normalize()?;
                    target_books.insert(book_id.clone(), inserted);
                    changed = true;
                }
            }
        }

        for (chat_id, incoming) in &other.chats {
            if let Some(existing) = candidate.chats.get_mut(chat_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.chats.insert(chat_id.clone(), inserted);
                changed = true;
            }
        }

        for (message_id, incoming) in &other.chat_messages {
            if let Some(existing) = candidate.chat_messages.get_mut(message_id) {
                if existing.merge_into(incoming)? {
                    changed = true;
                }
            } else {
                let mut inserted = incoming.clone();
                inserted.normalize()?;
                candidate.chat_messages.insert(message_id.clone(), inserted);
                changed = true;
            }
        }

        if changed || candidate != *self {
            *self = candidate;
        }
        Ok(changed)
    }

    pub fn merged(&self, other: &Self) -> MergeResult<Self> {
        let mut out = self.clone();
        out.merge_into(other)?;
        Ok(out)
    }

    fn compute_liveness(&self) -> LivenessMap {
        let mut live = LivenessMap::default();
        let mut chat_descendants: BTreeMap<String, Vec<EntityRef>> = BTreeMap::new();
        let mut book_descendants: BTreeMap<String, Vec<EntityRef>> = BTreeMap::new();
        let mut collection_descendants: BTreeMap<String, Vec<EntityRef>> = BTreeMap::new();

        for (id, msg) in &self.chat_messages {
            let eval = msg.evaluate_intrinsic();
            if eval.is_intrinsically_alive() {
                let survival = eval.into_survival(&[]);
                live.alive_chat_messages.insert(id.clone(), survival);
                chat_descendants
                    .entry(msg.chat_id.clone())
                    .or_default()
                    .push(EntityRef::ChatMessage { id: id.clone() });
            } else {
                live.suppressed_entities
                    .push(EntityRef::ChatMessage { id: id.clone() });
            }
        }

        for (id, chat) in &self.chats {
            let eval = chat.evaluate_intrinsic();
            let descendants = chat_descendants
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if eval.is_intrinsically_alive() || !descendants.is_empty() {
                let survival = eval.into_survival(descendants);
                live.alive_chats.insert(id.clone(), survival);
                book_descendants
                    .entry(chat.book_id.clone())
                    .or_default()
                    .push(EntityRef::Chat { id: id.clone() });
            } else {
                live.suppressed_entities
                    .push(EntityRef::Chat { id: id.clone() });
            }
        }

        for (id, hl) in &self.highlights {
            let eval = hl.evaluate_intrinsic();
            if eval.is_intrinsically_alive() {
                let survival = eval.into_survival(&[]);
                live.alive_highlights.insert(id.clone(), survival);
                book_descendants
                    .entry(hl.book_id.clone())
                    .or_default()
                    .push(EntityRef::Highlight { id: id.clone() });
            } else {
                live.suppressed_entities
                    .push(EntityRef::Highlight { id: id.clone() });
            }
        }

        for (id, bm) in &self.bookmarks {
            let eval = bm.evaluate_intrinsic();
            if eval.is_intrinsically_alive() {
                let survival = eval.into_survival(&[]);
                live.alive_bookmarks.insert(id.clone(), survival);
                book_descendants
                    .entry(bm.book_id.clone())
                    .or_default()
                    .push(EntityRef::Bookmark { id: id.clone() });
            } else {
                live.suppressed_entities
                    .push(EntityRef::Bookmark { id: id.clone() });
            }
        }

        for (id, vw) in &self.vocab_words {
            let eval = vw.evaluate_intrinsic();
            if eval.is_intrinsically_alive() {
                let survival = eval.into_survival(&[]);
                live.alive_vocab_words.insert(id.clone(), survival);
                book_descendants
                    .entry(vw.book_id.clone())
                    .or_default()
                    .push(EntityRef::VocabWord { id: id.clone() });
            } else {
                live.suppressed_entities
                    .push(EntityRef::VocabWord { id: id.clone() });
            }
        }

        for (collection_id, books) in &self.collection_memberships {
            for (book_id, rec) in books {
                if rec.is_present() {
                    live.alive_memberships
                        .insert((collection_id.clone(), book_id.clone()));
                    let entity = EntityRef::CollectionMembership {
                        collection_id: collection_id.clone(),
                        book_id: book_id.clone(),
                    };
                    book_descendants
                        .entry(book_id.clone())
                        .or_default()
                        .push(entity.clone());
                    collection_descendants
                        .entry(collection_id.clone())
                        .or_default()
                        .push(entity);
                }
            }
        }

        for (id, col) in &self.collections {
            let eval = col.evaluate_intrinsic();
            let descendants = collection_descendants
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if eval.is_intrinsically_alive() || !descendants.is_empty() {
                let survival = eval.into_survival(descendants);
                live.alive_collections.insert(id.clone(), survival);
            } else {
                live.suppressed_entities
                    .push(EntityRef::Collection { id: id.clone() });
            }
        }

        for (id, book) in &self.books {
            let eval = book.evaluate_intrinsic(self.reading_states.get(id));
            let descendants = book_descendants
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if eval.is_intrinsically_alive() || !descendants.is_empty() {
                let survival = eval.into_survival(descendants);
                live.alive_books.insert(id.clone(), survival);
            } else {
                live.suppressed_entities
                    .push(EntityRef::Book { id: id.clone() });
            }
        }

        live.suppressed_entities.sort();
        live.suppressed_entities.dedup();
        live
    }

    /// Full M2b library projection enforcing deletion suppression, ancestor
    /// survival, parent gating for unresolved children, deterministic ordering,
    /// and required content references.
    pub fn project(&self) -> ReplicaProjection {
        let mut live = self.compute_liveness();
        let mut projection = ReplicaProjection {
            suppressed_entities: live.suppressed_entities,
            ..ReplicaProjection::default()
        };

        let mut content_ref_set: BTreeSet<ContentRef> = BTreeSet::new();
        for (book_id, book) in &self.books {
            if let Some(survival) = live.alive_books.remove(book_id) {
                content_ref_set.insert(book.file_ref.clone());
                if let Some(cover) = &book.cover_ref {
                    content_ref_set.insert(cover.clone());
                }
                projection
                    .books
                    .insert(book_id.clone(), book.project(survival));
            }
        }

        for (book_id, rs) in &self.reading_states {
            if projection.books.contains_key(book_id) {
                let book_coverage = carried_coverage(&self.books[book_id].lifecycle);
                projection.reading_states.insert(
                    book_id.clone(),
                    rs.project_with_coverage(book_coverage.get("reading_state")),
                );
            } else if !self.books.contains_key(book_id) && !rs.position.is_empty() {
                projection.unresolved_children.push(UnresolvedChild {
                    entity: EntityRef::ReadingState {
                        book_id: book_id.clone(),
                    },
                    missing_parents: vec![EntityRef::Book {
                        id: book_id.clone(),
                    }],
                });
            }
        }

        for (highlight_id, hl) in &self.highlights {
            if let Some(survival) = live.alive_highlights.remove(highlight_id) {
                if projection.books.contains_key(&hl.book_id) {
                    projection
                        .highlights
                        .insert(highlight_id.clone(), hl.project_with_survival(survival));
                } else {
                    projection.unresolved_children.push(UnresolvedChild {
                        entity: EntityRef::Highlight {
                            id: highlight_id.clone(),
                        },
                        missing_parents: vec![EntityRef::Book {
                            id: hl.book_id.clone(),
                        }],
                    });
                }
            }
        }

        for (bookmark_id, bm) in &self.bookmarks {
            if let Some(survival) = live.alive_bookmarks.remove(bookmark_id) {
                if projection.books.contains_key(&bm.book_id) {
                    projection
                        .bookmarks
                        .insert(bookmark_id.clone(), bm.project(survival));
                } else {
                    projection.unresolved_children.push(UnresolvedChild {
                        entity: EntityRef::Bookmark {
                            id: bookmark_id.clone(),
                        },
                        missing_parents: vec![EntityRef::Book {
                            id: bm.book_id.clone(),
                        }],
                    });
                }
            }
        }

        for (vocab_id, vw) in &self.vocab_words {
            if let Some(survival) = live.alive_vocab_words.remove(vocab_id) {
                if projection.books.contains_key(&vw.book_id) {
                    projection
                        .vocab_words
                        .insert(vocab_id.clone(), vw.project(survival));
                } else {
                    projection.unresolved_children.push(UnresolvedChild {
                        entity: EntityRef::VocabWord {
                            id: vocab_id.clone(),
                        },
                        missing_parents: vec![EntityRef::Book {
                            id: vw.book_id.clone(),
                        }],
                    });
                }
            }
        }

        let mut visible_chat_survivals: BTreeMap<String, Option<DeletionSurvival>> = BTreeMap::new();
        for (chat_id, chat) in &self.chats {
            if let Some(survival) = live.alive_chats.remove(chat_id) {
                if projection.books.contains_key(&chat.book_id) {
                    visible_chat_survivals.insert(chat_id.clone(), survival);
                } else {
                    projection.unresolved_children.push(UnresolvedChild {
                        entity: EntityRef::Chat {
                            id: chat_id.clone(),
                        },
                        missing_parents: vec![EntityRef::Book {
                            id: chat.book_id.clone(),
                        }],
                    });
                }
            }
        }

        let mut messages_by_chat: BTreeMap<String, Vec<&ChatMessageRecord>> = BTreeMap::new();
        for (message_id, msg) in &self.chat_messages {
            if let Some(survival) = live.alive_chat_messages.remove(message_id) {
                if visible_chat_survivals.contains_key(&msg.chat_id) {
                    messages_by_chat
                        .entry(msg.chat_id.clone())
                        .or_default()
                        .push(msg);
                    projection
                        .chat_messages
                        .insert(message_id.clone(), msg.project(survival));
                } else {
                    let missing_parent = if let Some(chat) = self.chats.get(&msg.chat_id) {
                        EntityRef::Book {
                            id: chat.book_id.clone(),
                        }
                    } else {
                        EntityRef::Chat {
                            id: msg.chat_id.clone(),
                        }
                    };
                    projection.unresolved_children.push(UnresolvedChild {
                        entity: EntityRef::ChatMessage {
                            id: message_id.clone(),
                        },
                        missing_parents: vec![missing_parent],
                    });
                }
            }
        }

        for (chat_id, survival) in visible_chat_survivals {
            let chat = &self.chats[&chat_id];
            let mut ordered = messages_by_chat.remove(&chat_id).unwrap_or_default();
            ordered.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
            projection
                .chats
                .insert(chat_id, chat.project(&ordered, survival));
        }

        let mut collection_books: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (collection_id, book_id) in live.alive_memberships {
            let mut missing_parents = Vec::new();
            if !live.alive_collections.contains_key(&collection_id) {
                missing_parents.push(EntityRef::Collection {
                    id: collection_id.clone(),
                });
            }
            if !projection.books.contains_key(&book_id) {
                missing_parents.push(EntityRef::Book {
                    id: book_id.clone(),
                });
            }
            if missing_parents.is_empty() {
                collection_books
                    .entry(collection_id.clone())
                    .or_default()
                    .push(book_id.clone());
                projection
                    .collection_memberships
                    .push(CollectionMembershipProjection {
                        collection_id,
                        book_id,
                    });
            } else {
                missing_parents.sort();
                projection.unresolved_children.push(UnresolvedChild {
                    entity: EntityRef::CollectionMembership {
                        collection_id,
                        book_id,
                    },
                    missing_parents,
                });
            }
        }

        for (collection_id, col) in &self.collections {
            if let Some(survival) = live.alive_collections.remove(collection_id) {
                let mut book_ids = collection_books.remove(collection_id).unwrap_or_default();
                book_ids.sort();
                projection
                    .collections
                    .insert(collection_id.clone(), col.project(book_ids, survival));
            }
        }

        let mut ordered_collections: Vec<&CollectionProjection> =
            projection.collections.values().collect();
        ordered_collections.sort_by(|a, b| {
            (a.sort_order, a.created_at, a.id.as_str()).cmp(&(
                b.sort_order,
                b.created_at,
                b.id.as_str(),
            ))
        });
        projection.collection_order = ordered_collections
            .into_iter()
            .map(|c| c.id.clone())
            .collect();

        projection.collection_memberships.sort();
        projection.content_refs = content_ref_set.into_iter().collect();
        projection.unresolved_children.sort();

        projection
    }

    /// Standalone M2a projection for schema v1 fixtures where `BookRecord`
    /// parents are not modeled.
    #[cfg(test)]
    pub(crate) fn project_m2a(&self) -> ReplicaProjection {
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
            ..ReplicaProjection::default()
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

    fn ensure_counter_headroom(&self, count: u64) -> MergeResult<()> {
        self.counter
            .checked_add(count)
            .ok_or(MergeError::InvalidCounter(0))?;
        Ok(())
    }

    fn peek_next_author(&self) -> MergeResult<AuthoringPair> {
        let next = self
            .counter
            .checked_add(1)
            .ok_or(MergeError::InvalidCounter(0))?;
        AuthoringPair::new(self.writer_id, next)
    }

    fn alloc_author(&mut self) -> MergeResult<AuthoringPair> {
        let author = self.peek_next_author()?;
        self.counter = author.counter;
        Ok(author)
    }

    fn ensure_book_not_suppressed(&self, book_id: &str) -> MergeResult<()> {
        if self.state.books.contains_key(book_id) {
            let live = self.state.compute_liveness();
            if !live.alive_books.contains_key(book_id) {
                return Err(MergeError::EntityDeleted {
                    kind: "book",
                    id: book_id.to_string(),
                });
            }
        }
        Ok(())
    }

    fn ensure_book_alive(&self, book_id: &str) -> MergeResult<()> {
        if !self.state.books.contains_key(book_id) {
            return Err(MergeError::MissingEntity {
                kind: "book",
                id: book_id.to_string(),
            });
        }
        self.ensure_book_not_suppressed(book_id)
    }

    fn ensure_highlight_alive(&self, highlight_id: &str) -> MergeResult<()> {
        let Some(hl) = self.state.highlights.get(highlight_id) else {
            return Err(MergeError::MissingEntity {
                kind: "highlight",
                id: highlight_id.to_string(),
            });
        };
        let live = self.state.compute_liveness();
        if !live.alive_highlights.contains_key(highlight_id) {
            return Err(MergeError::EntityDeleted {
                kind: "highlight",
                id: highlight_id.to_string(),
            });
        }
        if self.state.books.contains_key(&hl.book_id) && !live.alive_books.contains_key(&hl.book_id)
        {
            return Err(MergeError::EntityDeleted {
                kind: "book",
                id: hl.book_id.clone(),
            });
        }
        Ok(())
    }

    fn ensure_bookmark_alive(&self, bookmark_id: &str) -> MergeResult<()> {
        let Some(bm) = self.state.bookmarks.get(bookmark_id) else {
            return Err(MergeError::MissingEntity {
                kind: "bookmark",
                id: bookmark_id.to_string(),
            });
        };
        let live = self.state.compute_liveness();
        if !live.alive_bookmarks.contains_key(bookmark_id) {
            return Err(MergeError::EntityDeleted {
                kind: "bookmark",
                id: bookmark_id.to_string(),
            });
        }
        if self.state.books.contains_key(&bm.book_id) && !live.alive_books.contains_key(&bm.book_id)
        {
            return Err(MergeError::EntityDeleted {
                kind: "book",
                id: bm.book_id.clone(),
            });
        }
        Ok(())
    }

    fn ensure_vocab_alive(&self, vocab_id: &str) -> MergeResult<()> {
        let Some(vw) = self.state.vocab_words.get(vocab_id) else {
            return Err(MergeError::MissingEntity {
                kind: "vocab_word",
                id: vocab_id.to_string(),
            });
        };
        let live = self.state.compute_liveness();
        if !live.alive_vocab_words.contains_key(vocab_id) {
            return Err(MergeError::EntityDeleted {
                kind: "vocab_word",
                id: vocab_id.to_string(),
            });
        }
        if self.state.books.contains_key(&vw.book_id) && !live.alive_books.contains_key(&vw.book_id)
        {
            return Err(MergeError::EntityDeleted {
                kind: "book",
                id: vw.book_id.clone(),
            });
        }
        Ok(())
    }

    fn ensure_collection_alive(&self, collection_id: &str) -> MergeResult<()> {
        if !self.state.collections.contains_key(collection_id) {
            return Err(MergeError::MissingEntity {
                kind: "collection",
                id: collection_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_collections.contains_key(collection_id) {
            return Err(MergeError::EntityDeleted {
                kind: "collection",
                id: collection_id.to_string(),
            });
        }
        Ok(())
    }

    fn ensure_chat_alive(&self, chat_id: &str) -> MergeResult<()> {
        let Some(chat) = self.state.chats.get(chat_id) else {
            return Err(MergeError::MissingEntity {
                kind: "chat",
                id: chat_id.to_string(),
            });
        };
        let live = self.state.compute_liveness();
        if !live.alive_chats.contains_key(chat_id) {
            return Err(MergeError::EntityDeleted {
                kind: "chat",
                id: chat_id.to_string(),
            });
        }
        if self.state.books.contains_key(&chat.book_id)
            && !live.alive_books.contains_key(&chat.book_id)
        {
            return Err(MergeError::EntityDeleted {
                kind: "book",
                id: chat.book_id.clone(),
            });
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Books
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_book(
        &mut self,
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
    ) -> MergeResult<()> {
        if self.state.books.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId { kind: "book", id });
        }
        file_ref.validate()?;
        if let Some(cover) = &cover_ref {
            cover.validate()?;
        }
        if let Some(pos) = &initial_position {
            pos.validate()?;
        }

        let needed_counters = 3u64
            + u64::from(description.is_some())
            + u64::from(genre.is_some())
            + u64::from(initial_position.is_some());
        self.ensure_counter_headroom(needed_counters)?;

        let lifecycle_author = self.alloc_author()?;
        let title_author = self.alloc_author()?;
        let author_field_author = self.alloc_author()?;

        let mut record = BookRecord {
            id: id.clone(),
            format,
            file_ref,
            cover_ref,
            created_at,
            lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                LifecycleState::alive(),
                lifecycle_author,
                VersionVector::new(),
            )?)?,
            title: FieldRegister::from_candidate(FieldCandidate::new(
                title,
                title_author,
                VersionVector::new(),
            )?)?,
            author: FieldRegister::from_candidate(FieldCandidate::new(
                author,
                author_field_author,
                VersionVector::new(),
            )?)?,
            description: FieldRegister::new(),
            genre: FieldRegister::new(),
        };

        if let Some(desc) = description {
            let desc_author = self.alloc_author()?;
            record.description = FieldRegister::from_candidate(FieldCandidate::new(
                Some(desc),
                desc_author,
                VersionVector::new(),
            )?)?;
        }
        if let Some(g) = genre {
            let genre_author = self.alloc_author()?;
            record.genre = FieldRegister::from_candidate(FieldCandidate::new(
                Some(g),
                genre_author,
                VersionVector::new(),
            )?)?;
        }

        self.state.books.insert(id.clone(), record);

        if let Some(pos) = initial_position {
            let pos_author = self.alloc_author()?;
            let rs = ReadingStateRecord::new(
                id.clone(),
                FieldRegister::from_candidate(FieldCandidate::new(
                    pos,
                    pos_author,
                    VersionVector::new(),
                )?)?,
            )?;
            self.state.reading_states.insert(id, rs);
        }

        Ok(())
    }

    pub fn set_book_title(&mut self, book_id: &str, title: String) -> MergeResult<bool> {
        self.ensure_book_alive(book_id)?;
        let should_emit = {
            let record = &self.state.books[book_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .title
                .effective_register(covered.get("title"))
                .grouped_values();
            !(groups.len() == 1 && groups[0].value == title)
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self.state.books.get_mut(book_id).expect("checked above");
        record.title.author_superseding_all(author, title)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn set_book_author(&mut self, book_id: &str, book_author: String) -> MergeResult<bool> {
        self.ensure_book_alive(book_id)?;
        let should_emit = {
            let record = &self.state.books[book_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .author
                .effective_register(covered.get("author"))
                .grouped_values();
            !(groups.len() == 1 && groups[0].value == book_author)
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self.state.books.get_mut(book_id).expect("checked above");
        record.author.author_superseding_all(author, book_author)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn set_book_description(
        &mut self,
        book_id: &str,
        description: Option<String>,
    ) -> MergeResult<bool> {
        self.ensure_book_alive(book_id)?;
        let should_emit = {
            let record = &self.state.books[book_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .description
                .effective_register(covered.get("description"))
                .grouped_values();
            match groups.len() {
                0 => description.is_some(),
                1 => groups[0].value != description,
                _ => true,
            }
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self.state.books.get_mut(book_id).expect("checked above");
        record
            .description
            .author_superseding_all(author, description)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn set_book_genre(&mut self, book_id: &str, genre: Option<String>) -> MergeResult<bool> {
        self.ensure_book_alive(book_id)?;
        let should_emit = {
            let record = &self.state.books[book_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .genre
                .effective_register(covered.get("genre"))
                .grouped_values();
            match groups.len() {
                0 => genre.is_some(),
                1 => groups[0].value != genre,
                _ => true,
            }
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self.state.books.get_mut(book_id).expect("checked above");
        record.genre.author_superseding_all(author, genre)?;
        self.counter = author.counter;
        Ok(true)
    }

    /// Explicitly delete a book and every currently-alive descendant observed
    /// on this replica, recording the exact field versions covered by the
    /// delete.
    ///
    /// Deterministic counter allocation order:
    /// 1. Book lifecycle
    /// 2. Alive highlights (ascending id)
    /// 3. Alive bookmarks (ascending id)
    /// 4. Alive vocab words (ascending id)
    /// 5. Alive chats (ascending id), each followed by its alive messages (ascending id)
    /// 6. Currently-present collection memberships (ascending collection_id)
    pub fn delete_book(&mut self, book_id: &str) -> MergeResult<bool> {
        if !self.state.books.contains_key(book_id) {
            return Err(MergeError::MissingEntity {
                kind: "book",
                id: book_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_books.contains_key(book_id) {
            return Ok(false);
        }

        let hl_ids: Vec<String> = self
            .state
            .highlights
            .iter()
            .filter(|(id, hl)| hl.book_id == book_id && live.alive_highlights.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
        let bm_ids: Vec<String> = self
            .state
            .bookmarks
            .iter()
            .filter(|(id, bm)| bm.book_id == book_id && live.alive_bookmarks.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
        let vw_ids: Vec<String> = self
            .state
            .vocab_words
            .iter()
            .filter(|(id, vw)| vw.book_id == book_id && live.alive_vocab_words.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
        let chat_ids: Vec<String> = self
            .state
            .chats
            .iter()
            .filter(|(id, c)| c.book_id == book_id && live.alive_chats.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
        let chat_msg_ids: Vec<(String, Vec<String>)> = chat_ids
            .iter()
            .map(|chat_id| {
                let msg_ids = self
                    .state
                    .chat_messages
                    .iter()
                    .filter(|(id, m)| {
                        m.chat_id == *chat_id && live.alive_chat_messages.contains_key(*id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                (chat_id.clone(), msg_ids)
            })
            .collect();
        let membership_collections: Vec<String> = live
            .alive_memberships
            .iter()
            .filter(|(_, bid)| bid == book_id)
            .map(|(cid, _)| cid.clone())
            .collect();

        let total_msg_count: u64 = chat_msg_ids
            .iter()
            .map(|(_, msgs)| msgs.len() as u64)
            .sum();
        let needed_counters = 1u64
            .saturating_add(hl_ids.len() as u64)
            .saturating_add(bm_ids.len() as u64)
            .saturating_add(vw_ids.len() as u64)
            .saturating_add(chat_msg_ids.len() as u64)
            .saturating_add(total_msg_count)
            .saturating_add(membership_collections.len() as u64);
        self.ensure_counter_headroom(needed_counters)?;

        let book_covered = self.state.books[book_id]
            .covered_fields(self.state.reading_states.get(book_id));
        let book_author = self.alloc_author()?;
        self.state
            .books
            .get_mut(book_id)
            .expect("checked above")
            .lifecycle
            .author_superseding_all(book_author, LifecycleState::deleted(book_covered))?;

        for hl_id in hl_ids {
            let covered = self.state.highlights[&hl_id].covered_fields();
            let author = self.alloc_author()?;
            self.state
                .highlights
                .get_mut(&hl_id)
                .expect("checked above")
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))?;
        }

        for bm_id in bm_ids {
            let covered = self.state.bookmarks[&bm_id].covered_fields();
            let author = self.alloc_author()?;
            self.state
                .bookmarks
                .get_mut(&bm_id)
                .expect("checked above")
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))?;
        }

        for vw_id in vw_ids {
            let covered = self.state.vocab_words[&vw_id].covered_fields();
            let author = self.alloc_author()?;
            self.state
                .vocab_words
                .get_mut(&vw_id)
                .expect("checked above")
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))?;
        }

        for (chat_id, msg_ids) in chat_msg_ids {
            let covered = self.state.chats[&chat_id].covered_fields();
            let author = self.alloc_author()?;
            self.state
                .chats
                .get_mut(&chat_id)
                .expect("checked above")
                .lifecycle
                .author_superseding_all(author, LifecycleState::deleted(covered))?;

            for msg_id in msg_ids {
                let covered = self.state.chat_messages[&msg_id].covered_fields();
                let msg_author = self.alloc_author()?;
                self.state
                    .chat_messages
                    .get_mut(&msg_id)
                    .expect("checked above")
                    .lifecycle
                    .author_superseding_all(msg_author, LifecycleState::deleted(covered))?;
            }
        }

        for cid in membership_collections {
            let author = self.alloc_author()?;
            self.state
                .collection_memberships
                .get_mut(&cid)
                .and_then(|books| books.get_mut(book_id))
                .expect("alive membership must exist")
                .state
                .author_superseding_all(author, MembershipState::Removed)?;
        }

        self.open_sessions.remove(book_id);
        Ok(true)
    }

    /// Explicitly Keep a book that survived deletion, superseding the
    /// `shown_deletions` so later removing the surviving child cannot hide the
    /// book.
    pub fn keep_book(
        &mut self,
        book_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> MergeResult<bool> {
        if !self.state.books.contains_key(book_id) {
            return Err(MergeError::MissingEntity {
                kind: "book",
                id: book_id.to_string(),
            });
        }
        let author = self.peek_next_author()?;
        let record = self.state.books.get_mut(book_id).expect("checked above");
        author_keep(&mut record.lifecycle, "book", book_id, author, shown_deletions)?;
        self.counter = author.counter;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Reading state (M2a + M2b deletion guard)
    // -------------------------------------------------------------------------

    fn book_reading_state_coverage(&self, book_id: &str) -> Option<VersionVector> {
        self.state
            .books
            .get(book_id)
            .and_then(|book| carried_coverage(&book.lifecycle).remove("reading_state"))
    }

    fn single_visible_reading_position(
        record: &ReadingStateRecord,
        covered: Option<&VersionVector>,
    ) -> MergeResult<Option<ReadingPosition>> {
        let effective = record.position.effective_register(covered);
        let groups = effective.grouped_values();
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
        self.ensure_book_not_suppressed(book_id)?;
        let covered = self.book_reading_state_coverage(book_id);
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record, covered.as_ref())?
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
        self.ensure_book_not_suppressed(book_id)?;
        let covered = self.book_reading_state_coverage(book_id);
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record, covered.as_ref())?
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
        self.ensure_book_not_suppressed(book_id)?;
        let covered = self.book_reading_state_coverage(book_id);
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record, covered.as_ref())?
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
        self.ensure_book_not_suppressed(book_id)?;
        if self.open_sessions.contains_key(book_id) {
            return Ok(false);
        }

        let covered = self.book_reading_state_coverage(book_id);
        let (current, basis, next) = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record, covered.as_ref())?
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
        self.ensure_book_not_suppressed(book_id)?;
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
        self.ensure_book_not_suppressed(book_id)?;
        if let Some(mut session) = self.open_sessions.remove(book_id) {
            let result = self.relocate_from_session(book_id, progress, locator, &mut session);
            self.open_sessions.insert(book_id.to_string(), session);
            return result;
        }

        let covered = self.book_reading_state_coverage(book_id);
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record, covered.as_ref())?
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
        self.ensure_book_not_suppressed(book_id)?;
        let covered = self.book_reading_state_coverage(book_id);
        let next = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let current = Self::single_visible_reading_position(record, covered.as_ref())?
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
    /// tuple, superseding ONLY the `shown_authors` presented to the reader
    /// (plus any already-covered deleted competitors excluded from display).
    pub fn resolve_reading_state(
        &mut self,
        book_id: &str,
        position: ReadingPosition,
        shown_authors: &[AuthoringPair],
    ) -> MergeResult<bool> {
        self.ensure_book_not_suppressed(book_id)?;
        position.validate()?;
        let covered = self.book_reading_state_coverage(book_id);
        let (should_emit, basis) = {
            let record = self
                .state
                .reading_states
                .get(book_id)
                .ok_or_else(|| MergeError::MissingEntity {
                    kind: "reading_state",
                    id: book_id.to_string(),
                })?;
            let effective = record.position.effective_register(covered.as_ref());
            let eff_candidates = effective.candidates();
            if !eff_candidates.is_empty() && shown_authors.is_empty() {
                return Err(MergeError::EmptyResolutionBasis {
                    entity_id: book_id.to_string(),
                    field: "reading_state",
                });
            }
            for pair in shown_authors {
                if !eff_candidates.iter().any(|c| c.author == *pair) {
                    return Err(MergeError::MissingBaseCandidate {
                        entity_id: book_id.to_string(),
                        author: *pair,
                    });
                }
            }
            let emit = !(eff_candidates.len() == 1
                && shown_authors.iter().all(|pair| *pair == eff_candidates[0].author)
                && eff_candidates[0].value == position);
            let mut basis: Vec<AuthoringPair> = shown_authors.to_vec();
            for c in record.position.candidates() {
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
        let record = self
            .state
            .reading_states
            .get_mut(book_id)
            .expect("checked above");
        let candidate = record
            .position
            .author_based_on(book_id, author, position, &basis)?;
        self.counter = author.counter;
        if let Some(session) = self.open_sessions.get_mut(book_id) {
            *session = ReadingSession::new(candidate.value.clone(), vec![candidate])?;
        }
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Highlights
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_highlight(
        &mut self,
        id: String,
        book_id: String,
        cfi_range: String,
        text_content: Option<String>,
        color: String,
        note: Option<String>,
        created_at: Option<i64>,
    ) -> MergeResult<()> {
        if self.state.highlights.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId {
                kind: "highlight",
                id,
            });
        }
        self.ensure_book_not_suppressed(&book_id)?;
        self.ensure_counter_headroom(2 + u64::from(note.is_some()))?;

        let lifecycle_author = self.alloc_author()?;
        let color_author = self.alloc_author()?;
        let note_reg = if let Some(note_text) = note {
            let note_author = self.alloc_author()?;
            FieldRegister::from_candidate(FieldCandidate::new(
                Some(note_text),
                note_author,
                VersionVector::new(),
            )?)?
        } else {
            FieldRegister::new()
        };

        self.state.highlights.insert(
            id.clone(),
            HighlightRecord {
                id,
                book_id,
                cfi_range,
                text_content,
                created_at,
                lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                    LifecycleState::alive(),
                    lifecycle_author,
                    VersionVector::new(),
                )?)?,
                color: FieldRegister::from_candidate(FieldCandidate::new(
                    color,
                    color_author,
                    VersionVector::new(),
                )?)?,
                note: note_reg,
            },
        );
        Ok(())
    }

    pub fn set_highlight_color(
        &mut self,
        highlight_id: &str,
        color: String,
    ) -> MergeResult<bool> {
        self.ensure_highlight_alive(highlight_id)?;
        let should_emit = {
            let record = &self.state.highlights[highlight_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .color
                .effective_register(covered.get("color"))
                .grouped_values();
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
        self.ensure_highlight_alive(highlight_id)?;
        let should_emit = {
            let record = &self.state.highlights[highlight_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .note
                .effective_register(covered.get("note"))
                .grouped_values();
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
    /// superseding ONLY the `shown_authors` presented to the reader (plus any
    /// already-covered deleted competitors excluded from display).
    pub fn resolve_highlight_note(
        &mut self,
        highlight_id: &str,
        note: Option<String>,
        shown_authors: &[AuthoringPair],
    ) -> MergeResult<bool> {
        self.ensure_highlight_alive(highlight_id)?;
        let (should_emit, basis) = {
            let record = &self.state.highlights[highlight_id];
            let covered = carried_coverage(&record.lifecycle);
            let effective = record.note.effective_register(covered.get("note"));
            let eff_candidates = effective.candidates();
            if !eff_candidates.is_empty() && shown_authors.is_empty() {
                return Err(MergeError::EmptyResolutionBasis {
                    entity_id: highlight_id.to_string(),
                    field: "highlight.note",
                });
            }
            for pair in shown_authors {
                if !eff_candidates.iter().any(|c| c.author == *pair) {
                    return Err(MergeError::MissingBaseCandidate {
                        entity_id: highlight_id.to_string(),
                        author: *pair,
                    });
                }
            }
            let emit = !(eff_candidates.len() == 1
                && shown_authors.iter().all(|pair| *pair == eff_candidates[0].author)
                && eff_candidates[0].value == note);
            let mut basis: Vec<AuthoringPair> = shown_authors.to_vec();
            for c in record.note.candidates() {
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
        let record = self
            .state
            .highlights
            .get_mut(highlight_id)
            .expect("checked above");
        record
            .note
            .author_based_on(highlight_id, author, note, &basis)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn delete_highlight(&mut self, highlight_id: &str) -> MergeResult<bool> {
        if !self.state.highlights.contains_key(highlight_id) {
            return Err(MergeError::MissingEntity {
                kind: "highlight",
                id: highlight_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_highlights.contains_key(highlight_id) {
            return Ok(false);
        }
        let covered = self.state.highlights[highlight_id].covered_fields();
        let author = self.alloc_author()?;
        self.state
            .highlights
            .get_mut(highlight_id)
            .expect("checked above")
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))?;
        Ok(true)
    }

    pub fn keep_highlight(
        &mut self,
        highlight_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> MergeResult<bool> {
        if !self.state.highlights.contains_key(highlight_id) {
            return Err(MergeError::MissingEntity {
                kind: "highlight",
                id: highlight_id.to_string(),
            });
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .highlights
            .get_mut(highlight_id)
            .expect("checked above");
        author_keep(
            &mut record.lifecycle,
            "highlight",
            highlight_id,
            author,
            shown_deletions,
        )?;
        self.counter = author.counter;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Bookmarks
    // -------------------------------------------------------------------------

    pub fn create_bookmark(
        &mut self,
        id: String,
        book_id: String,
        cfi: String,
        label: Option<String>,
        created_at: i64,
    ) -> MergeResult<()> {
        if self.state.bookmarks.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId {
                kind: "bookmark",
                id,
            });
        }
        self.ensure_book_not_suppressed(&book_id)?;
        self.ensure_counter_headroom(1 + u64::from(label.is_some()))?;

        let lifecycle_author = self.alloc_author()?;
        let label_reg = if let Some(label_text) = label {
            let label_author = self.alloc_author()?;
            FieldRegister::from_candidate(FieldCandidate::new(
                Some(label_text),
                label_author,
                VersionVector::new(),
            )?)?
        } else {
            FieldRegister::new()
        };

        self.state.bookmarks.insert(
            id.clone(),
            BookmarkRecord {
                id,
                book_id,
                cfi,
                created_at,
                lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                    LifecycleState::alive(),
                    lifecycle_author,
                    VersionVector::new(),
                )?)?,
                label: label_reg,
            },
        );
        Ok(())
    }

    pub fn set_bookmark_label(
        &mut self,
        bookmark_id: &str,
        label: Option<String>,
    ) -> MergeResult<bool> {
        self.ensure_bookmark_alive(bookmark_id)?;
        let should_emit = {
            let record = &self.state.bookmarks[bookmark_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .label
                .effective_register(covered.get("label"))
                .grouped_values();
            match groups.len() {
                0 => label.is_some(),
                1 => groups[0].value != label,
                _ => true,
            }
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .bookmarks
            .get_mut(bookmark_id)
            .expect("checked above");
        record.label.author_superseding_all(author, label)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn delete_bookmark(&mut self, bookmark_id: &str) -> MergeResult<bool> {
        if !self.state.bookmarks.contains_key(bookmark_id) {
            return Err(MergeError::MissingEntity {
                kind: "bookmark",
                id: bookmark_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_bookmarks.contains_key(bookmark_id) {
            return Ok(false);
        }
        let covered = self.state.bookmarks[bookmark_id].covered_fields();
        let author = self.alloc_author()?;
        self.state
            .bookmarks
            .get_mut(bookmark_id)
            .expect("checked above")
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))?;
        Ok(true)
    }

    pub fn keep_bookmark(
        &mut self,
        bookmark_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> MergeResult<bool> {
        if !self.state.bookmarks.contains_key(bookmark_id) {
            return Err(MergeError::MissingEntity {
                kind: "bookmark",
                id: bookmark_id.to_string(),
            });
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .bookmarks
            .get_mut(bookmark_id)
            .expect("checked above");
        author_keep(
            &mut record.lifecycle,
            "bookmark",
            bookmark_id,
            author,
            shown_deletions,
        )?;
        self.counter = author.counter;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Vocabulary
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_vocab_word(
        &mut self,
        id: String,
        book_id: String,
        word: String,
        definition: String,
        context_sentence: Option<String>,
        context_explanation: Option<String>,
        cfi: Option<String>,
        created_at: i64,
    ) -> MergeResult<()> {
        if self.state.vocab_words.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId {
                kind: "vocab_word",
                id,
            });
        }
        self.ensure_book_not_suppressed(&book_id)?;
        self.ensure_counter_headroom(2)?;

        let lifecycle_author = self.alloc_author()?;
        let schedule_author = self.alloc_author()?;

        self.state.vocab_words.insert(
            id.clone(),
            VocabWordRecord {
                id,
                book_id,
                word,
                definition,
                context_sentence,
                context_explanation,
                cfi,
                created_at,
                lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                    LifecycleState::alive(),
                    lifecycle_author,
                    VersionVector::new(),
                )?)?,
                schedule: FieldRegister::from_candidate(FieldCandidate::new(
                    VocabSchedule {
                        mastery: VocabMastery::New,
                        next_review_at: None,
                    },
                    schedule_author,
                    VersionVector::new(),
                )?)?,
                reviews: ReviewCounter::new(0),
            },
        );
        Ok(())
    }

    /// Record one vocabulary review atomically updating the coupled
    /// `(mastery, next_review_at)` schedule and incrementing this writer's
    /// grow-only review count by 1.
    pub fn review_vocab_word(
        &mut self,
        vocab_id: &str,
        mastery: VocabMastery,
        next_review_at: Option<i64>,
    ) -> MergeResult<u64> {
        self.ensure_vocab_alive(vocab_id)?;
        let author = self.peek_next_author()?;
        let record = self
            .state
            .vocab_words
            .get_mut(vocab_id)
            .expect("checked above");
        let mut next_reviews = record.reviews.clone();
        let new_total = next_reviews.increment(self.writer_id, vocab_id)?;
        record.schedule.author_superseding_all(
            author,
            VocabSchedule {
                mastery,
                next_review_at,
            },
        )?;
        record.reviews = next_reviews;
        self.counter = author.counter;
        Ok(new_total)
    }

    pub fn delete_vocab_word(&mut self, vocab_id: &str) -> MergeResult<bool> {
        if !self.state.vocab_words.contains_key(vocab_id) {
            return Err(MergeError::MissingEntity {
                kind: "vocab_word",
                id: vocab_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_vocab_words.contains_key(vocab_id) {
            return Ok(false);
        }
        let covered = self.state.vocab_words[vocab_id].covered_fields();
        let author = self.alloc_author()?;
        self.state
            .vocab_words
            .get_mut(vocab_id)
            .expect("checked above")
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))?;
        Ok(true)
    }

    pub fn keep_vocab_word(
        &mut self,
        vocab_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> MergeResult<bool> {
        if !self.state.vocab_words.contains_key(vocab_id) {
            return Err(MergeError::MissingEntity {
                kind: "vocab_word",
                id: vocab_id.to_string(),
            });
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .vocab_words
            .get_mut(vocab_id)
            .expect("checked above");
        author_keep(
            &mut record.lifecycle,
            "vocab_word",
            vocab_id,
            author,
            shown_deletions,
        )?;
        self.counter = author.counter;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Collections & memberships
    // -------------------------------------------------------------------------

    pub fn create_collection(
        &mut self,
        id: String,
        name: String,
        sort_order: i32,
        created_at: i64,
    ) -> MergeResult<()> {
        if self.state.collections.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId {
                kind: "collection",
                id,
            });
        }
        self.ensure_counter_headroom(3)?;
        let lifecycle_author = self.alloc_author()?;
        let name_author = self.alloc_author()?;
        let order_author = self.alloc_author()?;

        self.state.collections.insert(
            id.clone(),
            CollectionRecord {
                id,
                created_at,
                lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                    LifecycleState::alive(),
                    lifecycle_author,
                    VersionVector::new(),
                )?)?,
                name: FieldRegister::from_candidate(FieldCandidate::new(
                    name,
                    name_author,
                    VersionVector::new(),
                )?)?,
                sort_order: FieldRegister::from_candidate(FieldCandidate::new(
                    sort_order,
                    order_author,
                    VersionVector::new(),
                )?)?,
            },
        );
        Ok(())
    }

    pub fn rename_collection(&mut self, collection_id: &str, name: String) -> MergeResult<bool> {
        self.ensure_collection_alive(collection_id)?;
        let should_emit = {
            let record = &self.state.collections[collection_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .name
                .effective_register(covered.get("name"))
                .grouped_values();
            !(groups.len() == 1 && groups[0].value == name)
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .collections
            .get_mut(collection_id)
            .expect("checked above");
        record.name.author_superseding_all(author, name)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn set_collection_sort_order(
        &mut self,
        collection_id: &str,
        sort_order: i32,
    ) -> MergeResult<bool> {
        self.ensure_collection_alive(collection_id)?;
        let should_emit = {
            let record = &self.state.collections[collection_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .sort_order
                .effective_register(covered.get("sort_order"))
                .grouped_values();
            !(groups.len() == 1 && groups[0].value == sort_order)
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .collections
            .get_mut(collection_id)
            .expect("checked above");
        record
            .sort_order
            .author_superseding_all(author, sort_order)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn delete_collection(&mut self, collection_id: &str) -> MergeResult<bool> {
        if !self.state.collections.contains_key(collection_id) {
            return Err(MergeError::MissingEntity {
                kind: "collection",
                id: collection_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_collections.contains_key(collection_id) {
            return Ok(false);
        }

        let member_books: Vec<String> = live
            .alive_memberships
            .iter()
            .filter(|(cid, _)| cid == collection_id)
            .map(|(_, bid)| bid.clone())
            .collect();
        self.ensure_counter_headroom(1u64.saturating_add(member_books.len() as u64))?;

        let covered = self.state.collections[collection_id].covered_fields();
        let author = self.alloc_author()?;
        self.state
            .collections
            .get_mut(collection_id)
            .expect("checked above")
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))?;

        for book_id in member_books {
            let rm_author = self.alloc_author()?;
            self.state
                .collection_memberships
                .get_mut(collection_id)
                .and_then(|books| books.get_mut(&book_id))
                .expect("alive membership must exist")
                .state
                .author_superseding_all(rm_author, MembershipState::Removed)?;
        }

        Ok(true)
    }

    pub fn keep_collection(
        &mut self,
        collection_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> MergeResult<bool> {
        if !self.state.collections.contains_key(collection_id) {
            return Err(MergeError::MissingEntity {
                kind: "collection",
                id: collection_id.to_string(),
            });
        }
        let author = self.peek_next_author()?;
        let record = self
            .state
            .collections
            .get_mut(collection_id)
            .expect("checked above");
        author_keep(
            &mut record.lifecycle,
            "collection",
            collection_id,
            author,
            shown_deletions,
        )?;
        self.counter = author.counter;
        Ok(true)
    }

    /// Add (or explicitly re-add after observing a removal) a book to a
    /// collection, superseding all observed membership candidates for the pair.
    pub fn add_book_to_collection(
        &mut self,
        collection_id: &str,
        book_id: &str,
    ) -> MergeResult<bool> {
        if self.state.collections.contains_key(collection_id) {
            self.ensure_collection_alive(collection_id)?;
        }
        self.ensure_book_not_suppressed(book_id)?;

        let already_present = self
            .state
            .collection_memberships
            .get(collection_id)
            .and_then(|books| books.get(book_id))
            .is_some_and(CollectionMembershipRecord::is_present);
        if already_present {
            return Ok(false);
        }

        let author = self.peek_next_author()?;
        let entry = self
            .state
            .collection_memberships
            .entry(collection_id.to_string())
            .or_default()
            .entry(book_id.to_string())
            .or_insert_with(|| CollectionMembershipRecord {
                collection_id: collection_id.to_string(),
                book_id: book_id.to_string(),
                state: FieldRegister::new(),
            });
        entry
            .state
            .author_superseding_all(author, MembershipState::Present)?;
        self.counter = author.counter;
        Ok(true)
    }

    /// Remove a book from a collection, superseding all observed membership
    /// candidates for the pair.
    pub fn remove_book_from_collection(
        &mut self,
        collection_id: &str,
        book_id: &str,
    ) -> MergeResult<bool> {
        let is_present = self
            .state
            .collection_memberships
            .get(collection_id)
            .and_then(|books| books.get(book_id))
            .is_some_and(CollectionMembershipRecord::is_present);
        if !is_present {
            return Ok(false);
        }

        let author = self.peek_next_author()?;
        let entry = self
            .state
            .collection_memberships
            .get_mut(collection_id)
            .and_then(|books| books.get_mut(book_id))
            .expect("checked above");
        entry
            .state
            .author_superseding_all(author, MembershipState::Removed)?;
        self.counter = author.counter;
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Chats & messages
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_chat(
        &mut self,
        id: String,
        book_id: String,
        title: String,
        model: Option<String>,
        pinned: bool,
        metadata: Option<String>,
        created_at: i64,
    ) -> MergeResult<()> {
        if self.state.chats.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId { kind: "chat", id });
        }
        self.ensure_book_not_suppressed(&book_id)?;
        self.ensure_counter_headroom(3)?;

        let lifecycle_author = self.alloc_author()?;
        let title_author = self.alloc_author()?;
        let pinned_author = self.alloc_author()?;

        self.state.chats.insert(
            id.clone(),
            ChatRecord {
                id,
                book_id,
                model,
                metadata,
                created_at,
                lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                    LifecycleState::alive(),
                    lifecycle_author,
                    VersionVector::new(),
                )?)?,
                title: FieldRegister::from_candidate(FieldCandidate::new(
                    title,
                    title_author,
                    VersionVector::new(),
                )?)?,
                pinned: FieldRegister::from_candidate(FieldCandidate::new(
                    pinned,
                    pinned_author,
                    VersionVector::new(),
                )?)?,
            },
        );
        Ok(())
    }

    pub fn rename_chat(&mut self, chat_id: &str, title: String) -> MergeResult<bool> {
        self.ensure_chat_alive(chat_id)?;
        let should_emit = {
            let record = &self.state.chats[chat_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .title
                .effective_register(covered.get("title"))
                .grouped_values();
            !(groups.len() == 1 && groups[0].value == title)
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self.state.chats.get_mut(chat_id).expect("checked above");
        record.title.author_superseding_all(author, title)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn set_chat_pinned(&mut self, chat_id: &str, pinned: bool) -> MergeResult<bool> {
        self.ensure_chat_alive(chat_id)?;
        let should_emit = {
            let record = &self.state.chats[chat_id];
            let covered = carried_coverage(&record.lifecycle);
            let groups = record
                .pinned
                .effective_register(covered.get("pinned"))
                .grouped_values();
            !(groups.len() == 1 && groups[0].value == pinned)
        };
        if !should_emit {
            return Ok(false);
        }
        let author = self.peek_next_author()?;
        let record = self.state.chats.get_mut(chat_id).expect("checked above");
        record.pinned.author_superseding_all(author, pinned)?;
        self.counter = author.counter;
        Ok(true)
    }

    pub fn delete_chat(&mut self, chat_id: &str) -> MergeResult<bool> {
        if !self.state.chats.contains_key(chat_id) {
            return Err(MergeError::MissingEntity {
                kind: "chat",
                id: chat_id.to_string(),
            });
        }
        let live = self.state.compute_liveness();
        if !live.alive_chats.contains_key(chat_id) {
            return Ok(false);
        }

        let msg_ids: Vec<String> = self
            .state
            .chat_messages
            .iter()
            .filter(|(id, m)| m.chat_id == chat_id && live.alive_chat_messages.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
        self.ensure_counter_headroom(1u64.saturating_add(msg_ids.len() as u64))?;

        let covered = self.state.chats[chat_id].covered_fields();
        let author = self.alloc_author()?;
        self.state
            .chats
            .get_mut(chat_id)
            .expect("checked above")
            .lifecycle
            .author_superseding_all(author, LifecycleState::deleted(covered))?;

        for msg_id in msg_ids {
            let msg_covered = self.state.chat_messages[&msg_id].covered_fields();
            let msg_author = self.alloc_author()?;
            self.state
                .chat_messages
                .get_mut(&msg_id)
                .expect("checked above")
                .lifecycle
                .author_superseding_all(msg_author, LifecycleState::deleted(msg_covered))?;
        }
        Ok(true)
    }

    pub fn keep_chat(
        &mut self,
        chat_id: &str,
        shown_deletions: &[AuthoringPair],
    ) -> MergeResult<bool> {
        if !self.state.chats.contains_key(chat_id) {
            return Err(MergeError::MissingEntity {
                kind: "chat",
                id: chat_id.to_string(),
            });
        }
        let author = self.peek_next_author()?;
        let record = self.state.chats.get_mut(chat_id).expect("checked above");
        author_keep(&mut record.lifecycle, "chat", chat_id, author, shown_deletions)?;
        self.counter = author.counter;
        Ok(true)
    }

    /// Append a new message to `chat_id`, assigning a per-chat logical `order`
    /// one higher than the largest observed message order in that chat so
    /// replies always follow their prompts despite clock skew.
    #[allow(clippy::too_many_arguments)]
    pub fn add_chat_message(
        &mut self,
        id: String,
        chat_id: String,
        role: String,
        content: String,
        context: Option<String>,
        metadata: Option<String>,
        created_at: i64,
    ) -> MergeResult<u64> {
        if self.state.chat_messages.contains_key(&id) {
            return Err(MergeError::DuplicateEntityId {
                kind: "chat_message",
                id,
            });
        }
        if role.trim().is_empty() {
            return Err(MergeError::InvalidMessageRole { id });
        }
        self.ensure_chat_alive(&chat_id)?;

        let max_order = self
            .state
            .chat_messages
            .values()
            .filter(|m| m.chat_id == chat_id)
            .map(|m| m.order)
            .max()
            .unwrap_or(0);
        let order = max_order
            .checked_add(1)
            .ok_or(MergeError::InvalidMessageOrder(0))?;
        let lifecycle_author = self.alloc_author()?;

        let record = ChatMessageRecord {
            id: id.clone(),
            chat_id,
            role,
            content,
            context,
            metadata,
            order,
            created_at,
            lifecycle: FieldRegister::from_candidate(FieldCandidate::new(
                LifecycleState::alive(),
                lifecycle_author,
                VersionVector::new(),
            )?)?,
        };
        record.validate()?;
        self.state.chat_messages.insert(id, record);
        Ok(order)
    }
}
