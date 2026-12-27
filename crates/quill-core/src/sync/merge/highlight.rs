use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lifecycle::{
    carried_coverage, evaluate_intrinsic_lifecycle, merge_covered_fields, merge_lifecycle,
    normalize_lifecycle, DeletionSurvival, IntrinsicLifecycleEval, LifecycleState,
};
use super::version::{AuthoringPair, FieldRegister, MergeError, MergeResult, VersionVector};

/// One distinct surviving highlight note value with every surviving authoring
/// pair that concurrently produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteVariant {
    pub value: Option<String>,
    pub authors: Vec<AuthoringPair>,
}

/// Deterministic projection of a highlight's independently merged color and
/// multi-value note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightProjection {
    pub color: Option<String>,
    pub note: Option<String>,
    pub note_variants: Vec<NoteVariant>,
    pub has_note_conflict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightRecord {
    pub id: String,
    pub book_id: String,
    pub cfi_range: String,
    pub text_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(default, skip_serializing_if = "FieldRegister::is_empty")]
    pub lifecycle: FieldRegister<LifecycleState>,
    pub color: FieldRegister<String>,
    pub note: FieldRegister<Option<String>>,
}

impl HighlightRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.lifecycle.validate()?;
        self.color.validate()?;
        self.note.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        normalize_lifecycle(&mut self.lifecycle)?;
        self.color.normalize()?;
        self.note.normalize()?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.book_id != other.book_id
            || self.cfi_range != other.cfi_range
            || self.text_content != other.text_content
            || self.created_at != other.created_at
        {
            return Err(MergeError::HighlightAnchorMismatch {
                id: self.id.clone(),
            });
        }
        let lifecycle_changed = merge_lifecycle(&mut self.lifecycle, &other.lifecycle)?;
        let color_changed = self.color.merge_into(&other.color)?;
        let note_changed = self.note.merge_into(&other.note)?;
        Ok(lifecycle_changed || color_changed || note_changed)
    }

    pub fn covered_fields(&self) -> BTreeMap<String, VersionVector> {
        let mut current = BTreeMap::new();
        for (name, vv) in [
            ("color", self.color.supersedes_all()),
            ("note", self.note.supersedes_all()),
        ] {
            if !vv.is_empty() {
                current.insert(name.to_string(), vv);
            }
        }
        merge_covered_fields(carried_coverage(&self.lifecycle), current)
    }

    pub fn evaluate_intrinsic(&self) -> IntrinsicLifecycleEval {
        let color_authors = self.color.candidates().iter().map(|c| c.author).collect();
        let note_authors = self.note.candidates().iter().map(|c| c.author).collect();
        evaluate_intrinsic_lifecycle(
            &self.lifecycle,
            &[("color", color_authors), ("note", note_authors)],
            None,
        )
    }

    pub fn project(&self) -> HighlightProjection {
        self.project_with_survival(None)
    }

    pub fn project_with_survival(
        &self,
        survived_deletion: Option<DeletionSurvival>,
    ) -> HighlightProjection {
        let covered = carried_coverage(&self.lifecycle);
        let color = self
            .color
            .effective_register(covered.get("color"))
            .project_scalar()
            .cloned();
        let note_variants: Vec<NoteVariant> = self
            .note
            .effective_register(covered.get("note"))
            .grouped_values()
            .into_iter()
            .map(|group| NoteVariant {
                value: group.value,
                authors: group.authors,
            })
            .collect();
        let note = note_variants
            .first()
            .and_then(|variant| variant.value.clone());
        let has_note_conflict = note_variants.len() > 1;

        HighlightProjection {
            color,
            note,
            note_variants,
            has_note_conflict,
            survived_deletion,
        }
    }
}
