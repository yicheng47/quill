use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lifecycle::{
    carried_coverage, evaluate_intrinsic_lifecycle, merge_covered_fields, merge_lifecycle,
    normalize_lifecycle, DeletionSurvival, IntrinsicLifecycleEval, LifecycleState,
};
use super::version::{FieldRegister, MergeError, MergeResult, VersionVector};

/// Deterministic visible projection of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionProjection {
    pub id: String,
    pub name: Option<String>,
    pub sort_order: i32,
    pub created_at: i64,
    pub book_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survived_deletion: Option<DeletionSurvival>,
}

/// Synced collection record with independently merged `name` and `sort_order`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionRecord {
    pub id: String,
    pub created_at: i64,
    #[serde(default)]
    pub lifecycle: FieldRegister<LifecycleState>,
    #[serde(default)]
    pub name: FieldRegister<String>,
    #[serde(default)]
    pub sort_order: FieldRegister<i32>,
}

impl CollectionRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.lifecycle.validate()?;
        self.name.validate()?;
        self.sort_order.validate()?;
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        normalize_lifecycle(&mut self.lifecycle)?;
        self.name.normalize()?;
        self.sort_order.normalize()?;
        Ok(())
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.id != other.id || self.created_at != other.created_at {
            return Err(MergeError::EntityAnchorMismatch {
                kind: "collection",
                id: self.id.clone(),
            });
        }
        other.validate()?;
        let lifecycle_changed = merge_lifecycle(&mut self.lifecycle, &other.lifecycle)?;
        let name_changed = self.name.merge_into(&other.name)?;
        let order_changed = self.sort_order.merge_into(&other.sort_order)?;
        Ok(lifecycle_changed || name_changed || order_changed)
    }

    pub fn covered_fields(&self) -> BTreeMap<String, VersionVector> {
        let mut current = BTreeMap::new();
        for (name, vv) in [
            ("name", self.name.supersedes_all()),
            ("sort_order", self.sort_order.supersedes_all()),
        ] {
            if !vv.is_empty() {
                current.insert(name.to_string(), vv);
            }
        }
        merge_covered_fields(carried_coverage(&self.lifecycle), current)
    }

    pub fn evaluate_intrinsic(&self) -> IntrinsicLifecycleEval {
        let name_authors = self.name.candidates().iter().map(|c| c.author).collect();
        let order_authors = self
            .sort_order
            .candidates()
            .iter()
            .map(|c| c.author)
            .collect();
        evaluate_intrinsic_lifecycle(
            &self.lifecycle,
            &[("name", name_authors), ("sort_order", order_authors)],
            None,
        )
    }

    pub fn project(
        &self,
        book_ids: Vec<String>,
        survived_deletion: Option<DeletionSurvival>,
    ) -> CollectionProjection {
        let covered = carried_coverage(&self.lifecycle);
        let name = self
            .name
            .effective_register(covered.get("name"))
            .project_scalar()
            .cloned();
        let sort_order = self
            .sort_order
            .effective_register(covered.get("sort_order"))
            .project_scalar()
            .copied()
            .unwrap_or(0);
        CollectionProjection {
            id: self.id.clone(),
            name,
            sort_order,
            created_at: self.created_at,
            book_ids,
            survived_deletion,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipState {
    Present,
    Removed,
}

/// Visible collection-book membership entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CollectionMembershipProjection {
    pub collection_id: String,
    pub book_id: String,
}

/// Remove-wins causal register for a `(collection_id, book_id)` membership pair.
///
/// Any surviving `Removed` candidate wins over concurrent `Present` candidates;
/// a subsequent explicit re-add supersedes all observed candidates (including
/// prior removals) and restores membership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionMembershipRecord {
    pub collection_id: String,
    pub book_id: String,
    #[serde(default)]
    pub state: FieldRegister<MembershipState>,
}

impl CollectionMembershipRecord {
    pub fn validate(&self) -> MergeResult<()> {
        self.state.validate()
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        self.state.normalize()
    }

    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        if self.collection_id != other.collection_id || self.book_id != other.book_id {
            return Err(MergeError::MembershipKeyMismatch {
                collection_id: self.collection_id.clone(),
                book_id: self.book_id.clone(),
            });
        }
        other.validate()?;
        self.state.merge_into(&other.state)
    }

    /// Returns `true` iff there is at least one surviving candidate and NO
    /// surviving `Removed` candidate (concurrent removal wins).
    pub fn is_present(&self) -> bool {
        !self.state.is_empty()
            && !self
                .state
                .candidates()
                .iter()
                .any(|c| c.value == MembershipState::Removed)
    }
}
