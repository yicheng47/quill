use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lifecycle::{
    carried_coverage, evaluate_intrinsic_lifecycle, merge_covered_fields, merge_lifecycle,
    normalize_lifecycle, DeletionSurvival, IntrinsicLifecycleEval, LifecycleState,
};
use super::version::{FieldRegister, MergeError, MergeResult, VersionVector};

/// Deterministic visible projection of a bookmark (EPUB CFI or PDF v1 locator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkProjection {
    pub id: String,
    pub book_id: String,
    pub cfi: String,
    pub label: Option<String>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

/// Synced bookmark record retaining its exact EPUB or PDF locator and optional
/// label register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkRecord {
    pub id: String,
    pub book_id: String,
    pub cfi: String,
    pub created_at: i64,
    #[serde(default)]
    pub lifecycle: FieldRegister<LifecycleState>,
    #[serde(default)]
    pub label: FieldRegister<Option<String>>,
}

impl BookmarkRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.lifecycle.validate()?;
        self.label.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        normalize_lifecycle(&mut self.lifecycle)?;
        self.label.normalize()?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.book_id != other.book_id
            || self.cfi != other.cfi
            || self.created_at != other.created_at
        {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "bookmark",
                id: self.id.clone(),
            });
        }
        other.validate()?;
        let lifecycle_changed = merge_lifecycle(&mut self.lifecycle, &other.lifecycle)?;
        let label_changed = self.label.merge_into(&other.label)?;
        Ok(lifecycle_changed || label_changed)
    }

    pub fn covered_fields(&self) -> BTreeMap<String, VersionVector> {
        let mut current = BTreeMap::new();
        let label_vv = self.label.supersedes_all();
        if !label_vv.is_empty() {
            current.insert("label".to_string(), label_vv);
        }
        merge_covered_fields(carried_coverage(&self.lifecycle), current)
    }

    pub fn evaluate_intrinsic(&self) -> IntrinsicLifecycleEval {
        let label_authors = self.label.candidates().iter().map(|c| c.author).collect();
        evaluate_intrinsic_lifecycle(&self.lifecycle, &[("label", label_authors)], None)
    }

    pub fn project(&self, survived_deletion: Option<DeletionSurvival>) -> BookmarkProjection {
        let covered = carried_coverage(&self.lifecycle);
        let label = self
            .label
            .effective_register(covered.get("label"))
            .project_scalar()
            .cloned()
            .flatten();
        BookmarkProjection {
            id: self.id.clone(),
            book_id: self.book_id.clone(),
            cfi: self.cfi.clone(),
            label,
            created_at: self.created_at,
            survived_deletion,
        }
    }
}
