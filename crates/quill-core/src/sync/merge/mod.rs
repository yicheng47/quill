//! Deterministic offline reconciliation for reading state and highlights (#370 M2a).
//!
//! Each synced field tracks causally versioned candidates with an authoring pair
//! `(writer UUID, counter)` and a field-specific `supersedes` version vector.
//! Merging takes the union of candidates and drops any candidate superseded by
//! another candidate's causal history, producing identical normalized state and
//! projections regardless of delivery order or duplicates.

mod highlight;
mod reading_state;
mod replica;
mod version;

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod tests;

pub use highlight::{HighlightProjection, HighlightRecord, NoteVariant};
pub use reading_state::{
    ReadingPosition, ReadingPositionVariant, ReadingSession, ReadingStateProjection,
    ReadingStateRecord, ReadingStatus,
};
pub use replica::{Replica, ReplicaProjection, ReplicaState};
pub use version::{
    AuthoringPair, FieldCandidate, FieldRegister, MergeError, MergeResult, ValueGroup,
    VersionVector, WriterId,
};
