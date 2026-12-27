use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lifecycle::{
    carried_coverage, evaluate_intrinsic_lifecycle, merge_covered_fields, merge_lifecycle,
    normalize_lifecycle, DeletionSurvival, IntrinsicLifecycleEval, LifecycleState,
};
use super::reading_state::ReadingStateRecord;
use super::version::{AuthoringPair, FieldRegister, MergeError, MergeResult, VersionVector};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookFormat {
    Epub,
    Pdf,
}

impl BookFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Epub => "epub",
            Self::Pdf => "pdf",
        }
    }
}

/// Content-addressed reference to immutable book or cover bytes.
///
/// Separate from `BookRecord::id` so identical files can share immutable bytes
/// while keeping independent book IDs, metadata, reading state, and notes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ContentRef {
    pub digest: String,
    pub byte_length: u64,
    pub media_type: String,
}

impl ContentRef {
    pub fn new(
        digest: impl Into<String>,
        byte_length: u64,
        media_type: impl Into<String>,
    ) -> MergeResult<Self> {
        let content_ref = Self {
            digest: digest.into(),
            byte_length,
            media_type: media_type.into(),
        };
        content_ref.validate()?;
        Ok(content_ref)
    }

    pub fn validate(&self) -> MergeResult<()> {
        if self.digest.trim().is_empty() {
            return Err(MergeError::InvalidContentRef {
                reason: "digest must not be empty",
            });
        }
        if self.media_type.trim().is_empty() {
            return Err(MergeError::InvalidContentRef {
                reason: "media_type must not be empty",
            });
        }
        Ok(())
    }
}

/// Deterministic visible projection of a book's metadata and content references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookProjection {
    pub id: String,
    pub format: BookFormat,
    pub file_ref: ContentRef,
    pub cover_ref: Option<ContentRef>,
    pub created_at: i64,
    pub title: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

/// Synced catalog record for one book.
///
/// Local file paths (`file_path`, `cover_path`) and device-derived page counts
/// (`pages`) are intentionally excluded. Reading progress lives in
/// `ReadingStateRecord` keyed by the same `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookRecord {
    pub id: String,
    pub format: BookFormat,
    pub file_ref: ContentRef,
    pub cover_ref: Option<ContentRef>,
    pub created_at: i64,
    #[serde(default)]
    pub lifecycle: FieldRegister<LifecycleState>,
    #[serde(default)]
    pub title: FieldRegister<String>,
    #[serde(default)]
    pub author: FieldRegister<String>,
    #[serde(default)]
    pub description: FieldRegister<Option<String>>,
    #[serde(default)]
    pub genre: FieldRegister<Option<String>>,
}

impl BookRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.file_ref.validate()?;
        if let Some(cover) = &self.cover_ref {
            cover.validate()?;
        }
        self.lifecycle.validate()?;
        self.title.validate()?;
        self.author.validate()?;
        self.description.validate()?;
        self.genre.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.file_ref.validate()?;
        if let Some(cover) = &self.cover_ref {
            cover.validate()?;
        }
        normalize_lifecycle(&mut self.lifecycle)?;
        self.title.normalize()?;
        self.author.normalize()?;
        self.description.normalize()?;
        self.genre.normalize()?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.format != other.format
            || self.file_ref != other.file_ref
            || self.cover_ref != other.cover_ref
            || self.created_at != other.created_at
        {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "book",
                id: self.id.clone(),
            });
        }
        other.validate()?;
        let lifecycle_changed = merge_lifecycle(&mut self.lifecycle, &other.lifecycle)?;
        let title_changed = self.title.merge_into(&other.title)?;
        let author_changed = self.author.merge_into(&other.author)?;
        let desc_changed = self.description.merge_into(&other.description)?;
        let genre_changed = self.genre.merge_into(&other.genre)?;
        Ok(lifecycle_changed || title_changed || author_changed || desc_changed || genre_changed)
    }

    pub fn covered_fields(
        &self,
        reading_state: Option<&ReadingStateRecord>,
    ) -> BTreeMap<String, VersionVector> {
        let mut covered = carried_coverage(&self.lifecycle);
        let mut current = BTreeMap::new();
        for (name, vv) in [
            ("title", self.title.supersedes_all()),
            ("author", self.author.supersedes_all()),
            ("description", self.description.supersedes_all()),
            ("genre", self.genre.supersedes_all()),
        ] {
            if !vv.is_empty() {
                current.insert(name.to_string(), vv);
            }
        }
        if let Some(rs) = reading_state {
            let vv = rs.position.supersedes_all();
            if !vv.is_empty() {
                current.insert("reading_state".to_string(), vv);
            }
        }
        covered = merge_covered_fields(covered, current);
        covered
    }

    pub fn evaluate_intrinsic(
        &self,
        reading_state: Option<&ReadingStateRecord>,
    ) -> IntrinsicLifecycleEval {
        let mut fields: Vec<(&str, Vec<AuthoringPair>)> = vec![
            (
                "title",
                self.title.candidates().iter().map(|c| c.author).collect(),
            ),
            (
                "author",
                self.author.candidates().iter().map(|c| c.author).collect(),
            ),
            (
                "description",
                self.description
                    .candidates()
                    .iter()
                    .map(|c| c.author)
                    .collect(),
            ),
            (
                "genre",
                self.genre.candidates().iter().map(|c| c.author).collect(),
            ),
        ];
        if let Some(rs) = reading_state {
            fields.push((
                "reading_state",
                rs.position.candidates().iter().map(|c| c.author).collect(),
            ));
        }
        evaluate_intrinsic_lifecycle(&self.lifecycle, &fields, None)
    }

    pub fn project(&self, survived_deletion: Option<DeletionSurvival>) -> BookProjection {
        let covered = carried_coverage(&self.lifecycle);
        let title = self
            .title
            .effective_register(covered.get("title"))
            .project_scalar()
            .cloned();
        let author = self
            .author
            .effective_register(covered.get("author"))
            .project_scalar()
            .cloned();
        let description = self
            .description
            .effective_register(covered.get("description"))
            .project_scalar()
            .cloned()
            .flatten();
        let genre = self
            .genre
            .effective_register(covered.get("genre"))
            .project_scalar()
            .cloned()
            .flatten();
        BookProjection {
            id: self.id.clone(),
            format: self.format,
            file_ref: self.file_ref.clone(),
            cover_ref: self.cover_ref.clone(),
            created_at: self.created_at,
            title,
            author,
            description,
            genre,
            survived_deletion,
        }
    }
}
