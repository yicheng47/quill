use serde::{Deserialize, Serialize};

use super::version::{AuthoringPair, FieldRegister, MergeError, MergeResult};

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightRecord {
    pub id: String,
    pub book_id: String,
    pub cfi_range: String,
    pub text_content: Option<String>,
    pub color: FieldRegister<String>,
    pub note: FieldRegister<Option<String>>,
}

impl HighlightRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.color.validate()?;
        self.note.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.color.normalize()?;
        self.note.normalize()?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.book_id != other.book_id
            || self.cfi_range != other.cfi_range
            || self.text_content != other.text_content
        {
            return Err(MergeError::HighlightAnchorMismatch {
                id: self.id.clone(),
            });
        }
        let color_changed = self.color.merge_into(&other.color)?;
        let note_changed = self.note.merge_into(&other.note)?;
        Ok(color_changed || note_changed)
    }

    pub fn project(&self) -> HighlightProjection {
        let color = self.color.project_scalar().cloned();
        let note_variants: Vec<NoteVariant> = self
            .note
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
        }
    }
}
