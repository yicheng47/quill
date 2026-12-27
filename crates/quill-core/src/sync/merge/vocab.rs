use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lifecycle::{
    carried_coverage, evaluate_intrinsic_lifecycle, merge_covered_fields, merge_lifecycle,
    normalize_lifecycle, DeletionSurvival, IntrinsicLifecycleEval, LifecycleState,
};
use super::version::{FieldRegister, MergeError, MergeResult, VersionVector, WriterId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VocabMastery {
    New,
    Learning,
    Mastered,
}

impl VocabMastery {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Learning => "learning",
            Self::Mastered => "mastered",
        }
    }
}

/// Atomic vocabulary mastery and next-review timestamp tuple, versioned and
/// merged as one value so mastery and review schedule never mix across peers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VocabSchedule {
    pub mastery: VocabMastery,
    pub next_review_at: Option<i64>,
}

/// Grow-only review counter: `base_count + sum(writer_increments)`.
///
/// Merging takes the maximum per-writer increment so simultaneous offline
/// reviews across devices are each counted exactly once across replays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCounter {
    #[serde(default)]
    pub base_count: u64,
    #[serde(default)]
    pub writer_increments: BTreeMap<WriterId, u64>,
}

impl ReviewCounter {
    pub fn new(base_count: u64) -> Self {
        Self {
            base_count,
            writer_increments: BTreeMap::new(),
        }
    }

    pub fn normalize(&mut self) {
        self.writer_increments.retain(|_, count| *count > 0);
    }

    pub fn validate(&self, vocab_id: &str) -> MergeResult<()> {
        let _ = self.total_checked(vocab_id)?;
        Ok(())
    }

    pub fn total_checked(&self, vocab_id: &str) -> MergeResult<u64> {
        let mut total = self.base_count;
        for &inc in self.writer_increments.values() {
            total = total
                .checked_add(inc)
                .ok_or_else(|| MergeError::ReviewCountOverflow {
                    id: vocab_id.to_string(),
                })?;
        }
        Ok(total)
    }

    pub fn total(&self) -> u64 {
        self.writer_increments
            .values()
            .fold(self.base_count, |acc, &inc| acc.saturating_add(inc))
    }

    pub fn increment(&mut self, writer: WriterId, vocab_id: &str) -> MergeResult<u64> {
        let next_writer_count = self
            .writer_increments
            .get(&writer)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| MergeError::ReviewCountOverflow {
                id: vocab_id.to_string(),
            })?;
        let mut candidate = self.clone();
        candidate
            .writer_increments
            .insert(writer, next_writer_count);
        let new_total = candidate.total_checked(vocab_id)?;
        *self = candidate;
        Ok(new_total)
    }

    pub fn merge_into(&mut self, other: &Self, vocab_id: &str) -> MergeResult<bool> {
        if self.base_count != other.base_count {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "vocab_word",
                id: vocab_id.to_string(),
            });
        }
        self.normalize();
        let mut candidate = self.clone();
        let mut changed = false;
        for (&writer, &count) in &other.writer_increments {
            if count == 0 {
                continue;
            }
            let slot = candidate.writer_increments.entry(writer).or_insert(0);
            if count > *slot {
                *slot = count;
                changed = true;
            }
        }
        candidate.validate(vocab_id)?;
        if changed {
            *self = candidate;
        }
        Ok(changed)
    }

    pub fn as_version_vector(&self) -> VersionVector {
        VersionVector::from_entries(self.writer_increments.clone())
    }
}

/// Deterministic visible projection of a vocabulary word.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocabWordProjection {
    pub id: String,
    pub book_id: String,
    pub word: String,
    pub definition: String,
    pub context_sentence: Option<String>,
    pub context_explanation: Option<String>,
    pub cfi: Option<String>,
    pub mastery: VocabMastery,
    pub next_review_at: Option<i64>,
    pub review_count: u64,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

/// Synced vocabulary record retaining EPUB/PDF locators, coupled mastery +
/// next-review schedule, and per-writer grow-only review counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocabWordRecord {
    pub id: String,
    pub book_id: String,
    pub word: String,
    pub definition: String,
    pub context_sentence: Option<String>,
    pub context_explanation: Option<String>,
    pub cfi: Option<String>,
    pub created_at: i64,
    #[serde(default)]
    pub lifecycle: FieldRegister<LifecycleState>,
    #[serde(default)]
    pub schedule: FieldRegister<VocabSchedule>,
    #[serde(default)]
    pub reviews: ReviewCounter,
}

impl VocabWordRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.lifecycle.validate()?;
        self.schedule.validate()?;
        self.reviews.validate(&self.id)?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        normalize_lifecycle(&mut self.lifecycle)?;
        self.schedule.normalize()?;
        self.reviews.normalize();
        self.reviews.validate(&self.id)?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.book_id != other.book_id
            || self.word != other.word
            || self.definition != other.definition
            || self.context_sentence != other.context_sentence
            || self.context_explanation != other.context_explanation
            || self.cfi != other.cfi
            || self.created_at != other.created_at
        {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "vocab_word",
                id: self.id.clone(),
            });
        }
        other.validate()?;
        let lifecycle_changed = merge_lifecycle(&mut self.lifecycle, &other.lifecycle)?;
        let schedule_changed = self.schedule.merge_into(&other.schedule)?;
        let reviews_changed = self.reviews.merge_into(&other.reviews, &self.id)?;
        Ok(lifecycle_changed || schedule_changed || reviews_changed)
    }

    pub fn covered_fields(&self) -> BTreeMap<String, VersionVector> {
        let mut current = BTreeMap::new();
        let schedule_vv = self.schedule.supersedes_all();
        if !schedule_vv.is_empty() {
            current.insert("schedule".to_string(), schedule_vv);
        }
        let reviews_vv = self.reviews.as_version_vector();
        if !reviews_vv.is_empty() {
            current.insert("reviews".to_string(), reviews_vv);
        }
        merge_covered_fields(carried_coverage(&self.lifecycle), current)
    }

    pub fn evaluate_intrinsic(&self) -> IntrinsicLifecycleEval {
        let schedule_authors = self.schedule.candidates().iter().map(|c| c.author).collect();
        evaluate_intrinsic_lifecycle(
            &self.lifecycle,
            &[("schedule", schedule_authors)],
            Some(&self.reviews.writer_increments),
        )
    }

    pub fn project(&self, survived_deletion: Option<DeletionSurvival>) -> VocabWordProjection {
        let covered = carried_coverage(&self.lifecycle);
        let projected_schedule = self
            .schedule
            .effective_register(covered.get("schedule"))
            .project_scalar()
            .cloned()
            .unwrap_or(VocabSchedule {
                mastery: VocabMastery::New,
                next_review_at: None,
            });
        VocabWordProjection {
            id: self.id.clone(),
            book_id: self.book_id.clone(),
            word: self.word.clone(),
            definition: self.definition.clone(),
            context_sentence: self.context_sentence.clone(),
            context_explanation: self.context_explanation.clone(),
            cfi: self.cfi.clone(),
            mastery: projected_schedule.mastery,
            next_review_at: projected_schedule.next_review_at,
            review_count: self.reviews.total(),
            created_at: self.created_at,
            survived_deletion,
        }
    }
}
