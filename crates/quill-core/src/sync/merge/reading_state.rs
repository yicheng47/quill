use serde::{Deserialize, Serialize};

use super::version::{
    AuthoringPair, FieldCandidate, FieldRegister, MergeError, MergeResult, VersionVector,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingStatus {
    Unread,
    Reading,
    Finished,
}

impl ReadingStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Reading => "reading",
            Self::Finished => "finished",
        }
    }
}

/// Atomic reading-state tuple versioned and merged as one value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReadingPosition {
    pub status: ReadingStatus,
    pub progress: u8,
    pub locator: Option<String>,
}

impl ReadingPosition {
    pub fn new(
        status: ReadingStatus,
        progress: u8,
        locator: Option<String>,
    ) -> MergeResult<Self> {
        let pos = Self {
            status,
            progress,
            locator,
        };
        pos.validate()?;
        Ok(pos)
    }

    pub fn validate(&self) -> MergeResult<()> {
        if self.progress > 100 {
            return Err(MergeError::InvalidProgress(self.progress));
        }
        if self.status == ReadingStatus::Finished && self.progress != 100 {
            return Err(MergeError::FinishedMustBeComplete(self.progress));
        }
        Ok(())
    }

    /// Marking a book finished always sets 100% while preserving its saved
    /// resume locator. Returns `None` if already finished at 100%.
    pub fn mark_finished(&self) -> Option<Self> {
        let next = Self {
            status: ReadingStatus::Finished,
            progress: 100,
            locator: self.locator.clone(),
        };
        (next != *self).then_some(next)
    }

    /// Marking a book unread preserves its saved progress and locator.
    /// Returns `None` if already unread.
    pub fn mark_unread(&self) -> Option<Self> {
        let next = Self {
            status: ReadingStatus::Unread,
            progress: self.progress,
            locator: self.locator.clone(),
        };
        (next != *self).then_some(next)
    }

    /// Explicit status change to Reading preserving progress and locator.
    pub fn mark_reading(&self) -> Option<Self> {
        let next = Self {
            status: ReadingStatus::Reading,
            progress: self.progress,
            locator: self.locator.clone(),
        };
        (next != *self).then_some(next)
    }

    /// Opening a book transitions `Unread -> Reading` while preserving the
    /// saved position. Opening a Reading or Finished book emits no sync edit
    /// and never lowers a Finished book's 100% completion.
    pub fn open(&self) -> Option<Self> {
        match self.status {
            ReadingStatus::Unread => Some(Self {
                status: ReadingStatus::Reading,
                progress: self.progress,
                locator: self.locator.clone(),
            }),
            ReadingStatus::Reading | ReadingStatus::Finished => None,
        }
    }

    /// Reader relocation callback (page turn or navigation).
    ///
    /// Suppresses unchanged relocations and initial-layout callbacks on a
    /// Finished book at its saved locator so reopening a Finished book cannot
    /// drop it below 100%. Navigating to a new locator moves into Reading
    /// (including moving backwards for a reread).
    pub fn relocate(
        &self,
        progress: u8,
        locator: Option<String>,
    ) -> MergeResult<Option<Self>> {
        if progress > 100 {
            return Err(MergeError::InvalidProgress(progress));
        }

        if self.status == ReadingStatus::Finished && self.locator == locator {
            return Ok(None);
        }

        if self.status == ReadingStatus::Reading
            && self.progress == progress
            && self.locator == locator
        {
            return Ok(None);
        }

        Ok(Some(Self {
            status: ReadingStatus::Reading,
            progress,
            locator,
        }))
    }

    /// Explicit intentional reread to a chosen position, allowing backwards
    /// movement even from a Finished book back to its saved locator.
    pub fn reread(
        &self,
        progress: u8,
        locator: Option<String>,
    ) -> MergeResult<Option<Self>> {
        let next = Self::new(ReadingStatus::Reading, progress, locator)?;
        Ok((next != *self).then_some(next))
    }
}

/// In-memory reading session snapshot captured when a reader opens a book.
///
/// Retaining the opened candidate(s) and their causal histories allows page
/// turns in an open reader to advance only the session's own causal lineage
/// even if a remote edit arrives and prunes the opened candidate before the
/// first turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingSession {
    pub position: ReadingPosition,
    pub basis: Vec<FieldCandidate<ReadingPosition>>,
}

impl ReadingSession {
    pub fn new(
        position: ReadingPosition,
        basis: Vec<FieldCandidate<ReadingPosition>>,
    ) -> MergeResult<Self> {
        let session = Self { position, basis };
        session.validate()?;
        Ok(session)
    }

    pub fn validate(&self) -> MergeResult<()> {
        self.position.validate()?;
        for candidate in &self.basis {
            candidate.validate()?;
            candidate.value.validate()?;
        }
        Ok(())
    }
}

/// One distinct surviving reading position together with all authoring pairs
/// that concurrently produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingPositionVariant {
    pub position: ReadingPosition,
    pub authors: Vec<AuthoringPair>,
}

/// Deterministic projection of a book's reading state.
///
/// Concurrent distinct positions prefer Finished, then greater progress, then
/// greatest authoring pair (unsigned UUID bytes, then numeric counter).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingStateProjection {
    pub projected: Option<ReadingPosition>,
    pub projected_authors: Vec<AuthoringPair>,
    pub alternates: Vec<ReadingPositionVariant>,
    pub has_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingStateRecord {
    pub book_id: String,
    pub position: FieldRegister<ReadingPosition>,
}

impl ReadingStateRecord {
    pub fn new(book_id: impl Into<String>, position: FieldRegister<ReadingPosition>) -> MergeResult<Self> {
        let mut record = Self {
            book_id: book_id.into(),
            position,
        };
        record.normalize()?;
        Ok(record)
    }

    pub fn validate(&self) -> MergeResult<()> {
        self.position.validate()?;
        for candidate in self.position.candidates() {
            candidate.value.validate()?;
        }
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.position.normalize()?;
        for candidate in self.position.candidates() {
            candidate.value.validate()?;
        }
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.book_id != other.book_id {
            return Err(MergeError::BookIdMismatch {
                expected: self.book_id.clone(),
                actual: other.book_id.clone(),
            });
        }
        other.validate()?;
        self.position.merge_into(&other.position)
    }

    pub fn project(&self) -> ReadingStateProjection {
        self.project_with_coverage(None)
    }

    pub fn project_with_coverage(
        &self,
        covered: Option<&VersionVector>,
    ) -> ReadingStateProjection {
        let effective = self.position.effective_register(covered);
        let mut groups = effective.grouped_values();
        groups.sort_by_key(|group| {
            std::cmp::Reverse((
                group.value.status == ReadingStatus::Finished,
                group.value.progress,
                group.max_author(),
            ))
        });

        let mut iter = groups.into_iter();
        let Some(primary) = iter.next() else {
            return ReadingStateProjection {
                projected: None,
                projected_authors: Vec::new(),
                alternates: Vec::new(),
                has_conflict: false,
            };
        };

        let alternates: Vec<ReadingPositionVariant> = iter
            .map(|group| ReadingPositionVariant {
                position: group.value,
                authors: group.authors,
            })
            .collect();
        let has_conflict = !alternates.is_empty();

        ReadingStateProjection {
            projected: Some(primary.value),
            projected_authors: primary.authors,
            alternates,
            has_conflict,
        }
    }
}
