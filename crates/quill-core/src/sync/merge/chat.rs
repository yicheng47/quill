use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lifecycle::{
    carried_coverage, evaluate_intrinsic_lifecycle, merge_covered_fields, merge_lifecycle,
    normalize_lifecycle, DeletionSurvival, IntrinsicLifecycleEval, LifecycleState,
};
use super::version::{FieldRegister, MergeError, MergeResult, VersionVector};

/// Deterministic visible projection of a chat thread, including message order
/// and last-message preview derived from the same `(order, id)` ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatProjection {
    pub id: String,
    pub book_id: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub pinned: bool,
    pub metadata: Option<String>,
    pub created_at: i64,
    pub message_ids: Vec<String>,
    pub message_count: usize,
    pub last_message_id: Option<String>,
    pub last_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

/// Synced chat record with independently merged `title` and `pinned` status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRecord {
    pub id: String,
    pub book_id: String,
    pub model: Option<String>,
    pub metadata: Option<String>,
    pub created_at: i64,
    #[serde(default)]
    pub lifecycle: FieldRegister<LifecycleState>,
    #[serde(default)]
    pub title: FieldRegister<String>,
    #[serde(default)]
    pub pinned: FieldRegister<bool>,
}

impl ChatRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.lifecycle.validate()?;
        self.title.validate()?;
        self.pinned.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        normalize_lifecycle(&mut self.lifecycle)?;
        self.title.normalize()?;
        self.pinned.normalize()?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.book_id != other.book_id
            || self.model != other.model
            || self.metadata != other.metadata
            || self.created_at != other.created_at
        {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "chat",
                id: self.id.clone(),
            });
        }
        other.validate()?;
        let lifecycle_changed = merge_lifecycle(&mut self.lifecycle, &other.lifecycle)?;
        let title_changed = self.title.merge_into(&other.title)?;
        let pinned_changed = self.pinned.merge_into(&other.pinned)?;
        Ok(lifecycle_changed || title_changed || pinned_changed)
    }

    pub fn covered_fields(&self) -> BTreeMap<String, VersionVector> {
        let mut current = BTreeMap::new();
        for (name, vv) in [
            ("title", self.title.supersedes_all()),
            ("pinned", self.pinned.supersedes_all()),
        ] {
            if !vv.is_empty() {
                current.insert(name.to_string(), vv);
            }
        }
        merge_covered_fields(carried_coverage(&self.lifecycle), current)
    }

    pub fn evaluate_intrinsic(&self) -> IntrinsicLifecycleEval {
        let title_authors = self.title.candidates().iter().map(|c| c.author).collect();
        let pinned_authors = self.pinned.candidates().iter().map(|c| c.author).collect();
        evaluate_intrinsic_lifecycle(
            &self.lifecycle,
            &[("title", title_authors), ("pinned", pinned_authors)],
            None,
        )
    }

    pub fn project(
        &self,
        ordered_messages: &[&ChatMessageRecord],
        survived_deletion: Option<DeletionSurvival>,
    ) -> ChatProjection {
        let covered = carried_coverage(&self.lifecycle);
        let title = self
            .title
            .effective_register(covered.get("title"))
            .project_scalar()
            .cloned();
        let pinned = self
            .pinned
            .effective_register(covered.get("pinned"))
            .project_scalar()
            .copied()
            .unwrap_or(false);
        let message_ids: Vec<String> = ordered_messages.iter().map(|m| m.id.clone()).collect();
        let message_count = message_ids.len();
        let (last_message_id, last_message) = ordered_messages
            .last()
            .map(|m| (Some(m.id.clone()), Some(m.content.clone())))
            .unwrap_or((None, None));
        ChatProjection {
            id: self.id.clone(),
            book_id: self.book_id.clone(),
            title,
            model: self.model.clone(),
            pinned,
            metadata: self.metadata.clone(),
            created_at: self.created_at,
            message_ids,
            message_count,
            last_message_id,
            last_message,
            survived_deletion,
        }
    }
}

/// Deterministic visible projection of one chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageProjection {
    pub id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub context: Option<String>,
    pub metadata: Option<String>,
    pub order: u64,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

/// Synced immutable chat message with per-chat logical `order` (`>= 1`).
///
/// Ordering compares `(order ASC, id ASC)` in UTF-8 byte order so replies
/// always follow prompts they observed regardless of device clock skew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageRecord {
    pub id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub context: Option<String>,
    pub metadata: Option<String>,
    pub order: u64,
    pub created_at: i64,
    #[serde(default)]
    pub lifecycle: FieldRegister<LifecycleState>,
}

impl ChatMessageRecord {
    pub fn validate(&self) -> MergeResult<()> {
        if self.order == 0 {
            return Err(MergeError::InvalidMessageOrder(self.order));
        }
        if self.role.trim().is_empty() {
            return Err(MergeError::InvalidMessageRole {
                id: self.id.clone(),
            });
        }
        self.lifecycle.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.validate()?;
        normalize_lifecycle(&mut self.lifecycle)?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id
            || self.chat_id != other.chat_id
            || self.role != other.role
            || self.content != other.content
            || self.context != other.context
            || self.metadata != other.metadata
            || self.order != other.order
            || self.created_at != other.created_at
        {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "chat_message",
                id: self.id.clone(),
            });
        }
        other.validate()?;
        merge_lifecycle(&mut self.lifecycle, &other.lifecycle)
    }

    pub fn covered_fields(&self) -> BTreeMap<String, VersionVector> {
        carried_coverage(&self.lifecycle)
    }

    pub fn evaluate_intrinsic(&self) -> IntrinsicLifecycleEval {
        evaluate_intrinsic_lifecycle(&self.lifecycle, &[], None)
    }

    pub fn sort_key(&self) -> (u64, &str) {
        (self.order, self.id.as_str())
    }

    pub fn project(&self, survived_deletion: Option<DeletionSurvival>) -> ChatMessageProjection {
        ChatMessageProjection {
            id: self.id.clone(),
            chat_id: self.chat_id.clone(),
            role: self.role.clone(),
            content: self.content.clone(),
            context: self.context.clone(),
            metadata: self.metadata.clone(),
            order: self.order,
            created_at: self.created_at,
            survived_deletion,
        }
    }
}
