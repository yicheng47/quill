//! Deterministic offline reconciliation for library entities and explicit
//! deletions (#370 M2a + M2b).
//!
//! Each synced field tracks causally versioned candidates with an authoring pair
//! `(writer UUID, counter)` and a field-specific `supersedes` version vector.
//! Merging takes the union of candidates and drops any candidate superseded by
//! another candidate's causal history, producing identical normalized state and
//! projections regardless of delivery order, duplicates, or clock skew.

mod book;
mod bookmark;
mod chat;
mod collection;
mod highlight;
mod lifecycle;
mod reading_state;
mod replica;
mod version;
mod vocab;

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod tests;

pub use book::{BookFormat, BookProjection, BookRecord, ContentRef};
pub use bookmark::{BookmarkProjection, BookmarkRecord};
pub use chat::{ChatMessageProjection, ChatMessageRecord, ChatProjection, ChatRecord};
pub use collection::{
    CollectionMembershipProjection, CollectionMembershipRecord, CollectionProjection,
    CollectionRecord, MembershipState,
};
pub use highlight::{HighlightProjection, HighlightRecord, NoteVariant};
pub(crate) use lifecycle::author_keep;
pub use lifecycle::{
    DeletionSurvival, EntityRef, LifecycleState, SurvivalCause, UnresolvedChild,
};
pub use reading_state::{
    ReadingPosition, ReadingPositionVariant, ReadingSession, ReadingStateProjection,
    ReadingStateRecord, ReadingStatus,
};
pub use replica::{Replica, ReplicaProjection, ReplicaState, SyncDomain};
pub use version::{
    AuthoringPair, FieldCandidate, FieldRegister, MergeError, MergeResult, ValueGroup,
    VersionVector, WriterId,
};
pub use vocab::{
    ReviewCounter, VocabMastery, VocabSchedule, VocabWordProjection, VocabWordRecord,
};
