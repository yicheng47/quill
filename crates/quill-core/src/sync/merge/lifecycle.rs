use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::version::{
    AuthoringPair, FieldCandidate, FieldRegister, MergeError, MergeResult, VersionVector, WriterId,
};

/// Causal lifecycle value for any explicitly deletable entity.
///
/// `Alive` represents initial creation or an explicit reader `Keep`. When a
/// `Keep` supersedes one or more `Deleted` markers, `suppressed_fields`
/// transitively carries their covered field vectors so covered competitors
/// never resurface after Keep and a subsequent delete retains prior coverage
/// even across split-domain delivery.
///
/// `Deleted` records the exact field-scoped version vectors observed by the
/// deleter (including any transitively carried coverage) so stale copies stay
/// suppressed while concurrent edits on any field (or concurrent children)
/// keep the item alive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LifecycleState {
    Alive {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        suppressed_fields: BTreeMap<String, VersionVector>,
    },
    Deleted {
        #[serde(default)]
        covered_fields: BTreeMap<String, VersionVector>,
    },
}

impl LifecycleState {
    pub fn alive() -> Self {
        Self::Alive {
            suppressed_fields: BTreeMap::new(),
        }
    }

    pub fn alive_carrying(mut suppressed_fields: BTreeMap<String, VersionVector>) -> Self {
        normalize_covered_fields(&mut suppressed_fields);
        Self::Alive { suppressed_fields }
    }

    pub fn deleted(mut covered_fields: BTreeMap<String, VersionVector>) -> Self {
        normalize_covered_fields(&mut covered_fields);
        Self::Deleted { covered_fields }
    }

    pub fn normalize(&mut self) {
        match self {
            Self::Alive { suppressed_fields } => normalize_covered_fields(suppressed_fields),
            Self::Deleted { covered_fields } => normalize_covered_fields(covered_fields),
        }
    }

    pub fn is_deleted(&self) -> bool {
        matches!(self, Self::Deleted { .. })
    }

    pub fn carried_fields(&self) -> &BTreeMap<String, VersionVector> {
        match self {
            Self::Alive { suppressed_fields } => suppressed_fields,
            Self::Deleted { covered_fields } => covered_fields,
        }
    }
}

pub fn normalize_covered_fields(covered_fields: &mut BTreeMap<String, VersionVector>) {
    for vv in covered_fields.values_mut() {
        vv.normalize();
    }
    covered_fields.retain(|_, vv| !vv.is_empty());
}

pub fn merge_covered_fields(
    mut base: BTreeMap<String, VersionVector>,
    extra: BTreeMap<String, VersionVector>,
) -> BTreeMap<String, VersionVector> {
    for (field, vv) in extra {
        base.entry(field).or_default().merge_from(&vv);
    }
    normalize_covered_fields(&mut base);
    base
}

/// Union of field coverage carried by all surviving `Deleted` and `Alive`
/// lifecycle candidates.
///
/// Used both to filter covered competing values on surviving fields (including
/// after Keep) and to carry forward prior coverage transitively when authoring
/// a replacement delete.
pub fn carried_coverage(
    lifecycle: &FieldRegister<LifecycleState>,
) -> BTreeMap<String, VersionVector> {
    let mut union: BTreeMap<String, VersionVector> = BTreeMap::new();
    for candidate in lifecycle.candidates() {
        for (field, vv) in candidate.value.carried_fields() {
            union.entry(field.clone()).or_default().merge_from(vv);
        }
    }
    normalize_covered_fields(&mut union);
    union
}

pub fn normalize_lifecycle(register: &mut FieldRegister<LifecycleState>) -> MergeResult<()> {
    for candidate in &mut register.candidates {
        candidate.value.normalize();
    }
    register.normalize()
}

pub fn merge_lifecycle(
    target: &mut FieldRegister<LifecycleState>,
    other: &FieldRegister<LifecycleState>,
) -> MergeResult<bool> {
    let mut normalized_other = other.clone();
    normalize_lifecycle(&mut normalized_other)?;
    normalize_lifecycle(target)?;
    target.merge_into(&normalized_other)
}

/// Stable identifier referencing any synced library entity in survival causes,
/// suppressed lists, and unresolved-child diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntityRef {
    Book {
        id: String,
    },
    ReadingState {
        book_id: String,
    },
    Highlight {
        id: String,
    },
    Bookmark {
        id: String,
    },
    VocabWord {
        id: String,
    },
    Collection {
        id: String,
    },
    CollectionMembership {
        collection_id: String,
        book_id: String,
    },
    Chat {
        id: String,
    },
    ChatMessage {
        id: String,
    },
}

/// Concrete causal reason an entity stayed visible despite one or more active
/// deletion markers on its lifecycle register.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurvivalCause {
    ConcurrentKeep { author: AuthoringPair },
    ConcurrentFieldEdit { field: String, author: AuthoringPair },
    ConcurrentReview { writer: WriterId, count: u64 },
    SurvivingDescendant { entity: EntityRef },
}

/// Visible explanation for why an entity survived one or more active deletions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletionSurvival {
    pub deletion_authors: Vec<AuthoringPair>,
    pub causes: Vec<SurvivalCause>,
}

/// An alive child entity withheld from the visible projection because one or
/// more required parent records have not arrived yet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnresolvedChild {
    pub entity: EntityRef,
    pub missing_parents: Vec<EntityRef>,
}

/// Result of evaluating an entity's own lifecycle register and field versions
/// before bottom-up descendant propagation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntrinsicLifecycleEval {
    pub deletion_authors: Vec<AuthoringPair>,
    pub causes: Vec<SurvivalCause>,
}

impl IntrinsicLifecycleEval {
    pub fn has_active_deletion(&self) -> bool {
        !self.deletion_authors.is_empty()
    }

    pub fn is_intrinsically_alive(&self) -> bool {
        !self.has_active_deletion() || !self.causes.is_empty()
    }

    pub fn into_survival(mut self, extra_descendants: &[EntityRef]) -> Option<DeletionSurvival> {
        if !self.has_active_deletion() {
            return None;
        }
        for descendant in extra_descendants {
            self.causes.push(SurvivalCause::SurvivingDescendant {
                entity: descendant.clone(),
            });
        }
        if self.causes.is_empty() {
            return None;
        }
        self.causes.sort();
        self.causes.dedup();
        Some(DeletionSurvival {
            deletion_authors: self.deletion_authors,
            causes: self.causes,
        })
    }
}

/// Evaluate an entity's lifecycle register against its current field authors
/// and optional per-writer review counts.
///
/// A field version is covered if it appears in the union of carried coverage
/// across surviving `Deleted` and `Alive` candidates on `lifecycle`. Any
/// surviving `Alive` candidate, uncovered field edit, or uncovered review
/// increment keeps the entity alive and records the exact causal reason.
pub fn evaluate_intrinsic_lifecycle(
    lifecycle: &FieldRegister<LifecycleState>,
    field_authors: &[(&str, Vec<AuthoringPair>)],
    review_increments: Option<&BTreeMap<WriterId, u64>>,
) -> IntrinsicLifecycleEval {
    let mut deletion_authors: Vec<AuthoringPair> = Vec::new();
    let mut alive_authors: Vec<AuthoringPair> = Vec::new();
    let mut covered_union: BTreeMap<&str, VersionVector> = BTreeMap::new();

    for candidate in lifecycle.candidates() {
        match &candidate.value {
            LifecycleState::Alive { suppressed_fields } => {
                alive_authors.push(candidate.author);
                for (field, vv) in suppressed_fields {
                    covered_union
                        .entry(field.as_str())
                        .or_default()
                        .merge_from(vv);
                }
            }
            LifecycleState::Deleted { covered_fields } => {
                deletion_authors.push(candidate.author);
                for (field, vv) in covered_fields {
                    covered_union
                        .entry(field.as_str())
                        .or_default()
                        .merge_from(vv);
                }
            }
        }
    }

    if deletion_authors.is_empty() {
        return IntrinsicLifecycleEval {
            deletion_authors,
            causes: Vec::new(),
        };
    }

    deletion_authors.sort_by_key(|a| std::cmp::Reverse(*a));

    let mut causes: Vec<SurvivalCause> = Vec::new();
    for author in alive_authors {
        causes.push(SurvivalCause::ConcurrentKeep { author });
    }

    for (field, authors) in field_authors {
        let covered = covered_union.get(field);
        for &author in authors {
            if !covered.is_some_and(|vv| vv.contains(&author)) {
                causes.push(SurvivalCause::ConcurrentFieldEdit {
                    field: (*field).to_string(),
                    author,
                });
            }
        }
    }

    if let Some(increments) = review_increments {
        let covered_reviews = covered_union.get("reviews");
        for (&writer, &count) in increments {
            if count == 0 {
                continue;
            }
            let covered_count = covered_reviews.map_or(0, |vv| vv.get(&writer));
            if count > covered_count {
                causes.push(SurvivalCause::ConcurrentReview { writer, count });
            }
        }
    }

    causes.sort();
    causes.dedup();

    IntrinsicLifecycleEval {
        deletion_authors,
        causes,
    }
}

/// Author an explicit `Keep` (`LifecycleState::Alive`) superseding ONLY the
/// `shown_deletions` displayed to the reader plus any currently surviving
/// `Alive` candidates so unseen concurrent deletions are never silently dropped.
///
/// Transitively carries forward the covered field vectors from the superseded
/// basis candidates so covered competing field versions do not resurface after
/// Keep and a subsequent delete retains coverage across split-domain delivery.
pub fn author_keep(
    lifecycle: &mut FieldRegister<LifecycleState>,
    kind: &'static str,
    entity_id: &str,
    author: AuthoringPair,
    shown_deletions: &[AuthoringPair],
) -> MergeResult<FieldCandidate<LifecycleState>> {
    normalize_lifecycle(lifecycle)?;
    if shown_deletions.is_empty() {
        return Err(MergeError::EmptyKeepBasis {
            kind,
            id: entity_id.to_string(),
        });
    }

    let mut basis: Vec<AuthoringPair> = Vec::new();
    let mut suppressed_fields: BTreeMap<String, VersionVector> = BTreeMap::new();
    for pair in shown_deletions {
        let found = lifecycle
            .candidates()
            .iter()
            .find(|c| c.author == *pair)
            .ok_or_else(|| MergeError::MissingBaseCandidate {
                entity_id: entity_id.to_string(),
                author: *pair,
            })?;
        if !found.value.is_deleted() {
            return Err(MergeError::KeepBasisNotDeletion {
                kind,
                id: entity_id.to_string(),
                author: *pair,
            });
        }
        if !basis.contains(pair) {
            basis.push(*pair);
            for (field, vv) in found.value.carried_fields() {
                suppressed_fields
                    .entry(field.clone())
                    .or_default()
                    .merge_from(vv);
            }
        }
    }

    for candidate in lifecycle.candidates() {
        if !candidate.value.is_deleted() && !basis.contains(&candidate.author) {
            basis.push(candidate.author);
            for (field, vv) in candidate.value.carried_fields() {
                suppressed_fields
                    .entry(field.clone())
                    .or_default()
                    .merge_from(vv);
            }
        }
    }

    lifecycle.author_based_on(
        entity_id,
        author,
        LifecycleState::alive_carrying(suppressed_fields),
        &basis,
    )
}
