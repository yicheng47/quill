use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MergeError {
    #[error("invalid writer UUID: {0}")]
    InvalidWriterId(String),
    #[error("invalid counter {0}: authoring counters must be >= 1")]
    InvalidCounter(u64),
    #[error("invalid reading progress {0}: must be in 0..=100")]
    InvalidProgress(u8),
    #[error("finished reading state must have progress 100, got {0}")]
    FinishedMustBeComplete(u8),
    #[error("reading state book_id mismatch: expected {expected}, got {actual}")]
    BookIdMismatch { expected: String, actual: String },
    #[error("candidate authored by {author} cannot supersede itself")]
    SelfSupersedingCandidate { author: AuthoringPair },
    #[error("candidate authored by {author} must supersede writer's prior candidate {prior} on this field")]
    CausalOrderViolation {
        author: AuthoringPair,
        prior: AuthoringPair,
    },
    #[error("conflicting duplicate candidate for authoring pair {author}")]
    ConflictingDuplicateAuthor { author: AuthoringPair },
    #[error("unresolved conflict on {field} for {entity_id} requires explicit resolution or session basis")]
    UnresolvedConflict {
        entity_id: String,
        field: &'static str,
    },
    #[error("missing base candidate {author} for {entity_id}")]
    MissingBaseCandidate {
        entity_id: String,
        author: AuthoringPair,
    },
    #[error("resolution on {field} for {entity_id} requires at least one shown candidate")]
    EmptyResolutionBasis {
        entity_id: String,
        field: &'static str,
    },
    #[error("missing {kind} entity: {id}")]
    MissingEntity { kind: &'static str, id: String },
    #[error("duplicate {kind} entity id: {id}")]
    DuplicateEntityId { kind: &'static str, id: String },
    #[error("{kind} entity {id} is deleted")]
    EntityDeleted { kind: &'static str, id: String },
    #[error("highlight anchor mismatch for id {id}")]
    HighlightAnchorMismatch { id: String },
    #[error("{kind} anchor mismatch for id {id}")]
    EntityAnchorMismatch { kind: &'static str, id: String },
    #[error("invalid content reference: {reason}")]
    InvalidContentRef { reason: &'static str },
    #[error("invalid chat message order {0}: message order must be >= 1")]
    InvalidMessageOrder(u64),
    #[error("invalid chat message role for {id}: role must not be empty")]
    InvalidMessageRole { id: String },
    #[error("review count overflow for vocab word {id}")]
    ReviewCountOverflow { id: String },
    #[error("{kind} entity {id} has an empty lifecycle register")]
    EmptyLifecycle { kind: &'static str, id: String },
    #[error("keep on {kind} {id} requires at least one shown deletion marker")]
    EmptyKeepBasis { kind: &'static str, id: String },
    #[error("keep on {kind} {id} referenced non-deletion lifecycle candidate {author}")]
    KeepBasisNotDeletion {
        kind: &'static str,
        id: String,
        author: AuthoringPair,
    },
    #[error("collection membership map key mismatch for collection {collection_id} and book {book_id}")]
    MembershipKeyMismatch {
        collection_id: String,
        book_id: String,
    },
}

pub type MergeResult<T> = Result<T, MergeError>;

/// Stable per-replica writer UUID.
///
/// Ordering compares the raw 16 unsigned UUID bytes in network byte order so
/// tie-breaking is identical in Rust and Swift regardless of string casing or
/// signed-byte quirks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WriterId(Uuid);

impl WriterId {
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub fn parse(raw: &str) -> MergeResult<Self> {
        Uuid::parse_str(raw)
            .map(Self)
            .map_err(|_| MergeError::InvalidWriterId(raw.to_string()))
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        self.0.as_bytes()
    }
}

impl Ord for WriterId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl PartialOrd for WriterId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for WriterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

impl FromStr for WriterId {
    type Err = MergeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for WriterId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for WriterId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Globally unique identifier for a single authored edit.
///
/// Tie-breaking compares `writer` by unsigned UUID bytes first, then `counter`
/// numerically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AuthoringPair {
    pub writer: WriterId,
    pub counter: u64,
}

impl AuthoringPair {
    pub fn new(writer: WriterId, counter: u64) -> MergeResult<Self> {
        if counter == 0 {
            return Err(MergeError::InvalidCounter(counter));
        }
        Ok(Self { writer, counter })
    }

    pub fn validate(&self) -> MergeResult<()> {
        if self.counter == 0 {
            return Err(MergeError::InvalidCounter(self.counter));
        }
        Ok(())
    }
}

impl Ord for AuthoringPair {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.writer
            .cmp(&other.writer)
            .then_with(|| self.counter.cmp(&other.counter))
    }
}

impl PartialOrd for AuthoringPair {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for AuthoringPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.writer, self.counter)
    }
}

/// Field-specific causal history recording the highest superseded counter per
/// writer. Zero entries are omitted on normalization and deserialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "BTreeMap<WriterId, u64>", into = "BTreeMap<WriterId, u64>")]
pub struct VersionVector {
    entries: BTreeMap<WriterId, u64>,
}

impl From<BTreeMap<WriterId, u64>> for VersionVector {
    fn from(entries: BTreeMap<WriterId, u64>) -> Self {
        Self::from_entries(entries)
    }
}

impl From<VersionVector> for BTreeMap<WriterId, u64> {
    fn from(mut vv: VersionVector) -> Self {
        vv.normalize();
        vv.entries
    }
}

impl VersionVector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_entries(entries: BTreeMap<WriterId, u64>) -> Self {
        let mut vv = Self { entries };
        vv.normalize();
        vv
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &BTreeMap<WriterId, u64> {
        &self.entries
    }

    pub fn get(&self, writer: &WriterId) -> u64 {
        self.entries.get(writer).copied().unwrap_or(0)
    }

    pub fn contains(&self, pair: &AuthoringPair) -> bool {
        pair.counter > 0 && self.get(&pair.writer) >= pair.counter
    }

    pub fn observe(&mut self, writer: WriterId, counter: u64) {
        if counter == 0 {
            return;
        }
        let slot = self.entries.entry(writer).or_insert(0);
        if counter > *slot {
            *slot = counter;
        }
    }

    pub fn insert(&mut self, pair: AuthoringPair) {
        self.observe(pair.writer, pair.counter);
    }

    pub fn merge_from(&mut self, other: &Self) {
        for (&writer, &counter) in &other.entries {
            self.observe(writer, counter);
        }
    }

    pub fn merged(&self, other: &Self) -> Self {
        let mut out = self.clone();
        out.merge_from(other);
        out
    }

    pub fn dominates(&self, other: &Self) -> bool {
        other
            .entries
            .iter()
            .all(|(writer, &counter)| self.get(writer) >= counter)
    }

    pub fn normalize(&mut self) {
        self.entries.retain(|_, counter| *counter > 0);
    }
}

/// One causally versioned candidate value for a single synced field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldCandidate<T> {
    pub value: T,
    pub author: AuthoringPair,
    #[serde(default)]
    pub supersedes: VersionVector,
}

impl<T> FieldCandidate<T> {
    pub fn new(value: T, author: AuthoringPair, mut supersedes: VersionVector) -> MergeResult<Self> {
        supersedes.normalize();
        let candidate = Self {
            value,
            author,
            supersedes,
        };
        candidate.validate()?;
        Ok(candidate)
    }

    pub fn validate(&self) -> MergeResult<()> {
        self.author.validate()?;
        if self.supersedes.contains(&self.author) {
            return Err(MergeError::SelfSupersedingCandidate {
                author: self.author,
            });
        }
        Ok(())
    }

    /// Returns `true` when this candidate's causal history supersedes `other`.
    pub fn supersedes_candidate(&self, other: &Self) -> bool {
        self.supersedes.contains(&other.author)
    }
}

/// Deduplicated view of equal concurrent values together with every surviving
/// authoring pair that produced that value (sorted descending by authoring pair).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueGroup<T> {
    pub value: T,
    pub authors: Vec<AuthoringPair>,
}

impl<T> ValueGroup<T> {
    pub fn max_author(&self) -> AuthoringPair {
        self.authors[0]
    }
}

/// Multi-value causal register for a single field.
///
/// Merging takes the union of candidates and drops any candidate superseded by
/// another candidate's field-specific version vector. Candidates are always
/// stored in canonical descending `AuthoringPair` order so equality and JSON
/// output are completely independent of delivery order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldRegister<T> {
    pub candidates: Vec<FieldCandidate<T>>,
}

impl<T> Default for FieldRegister<T> {
    fn default() -> Self {
        Self {
            candidates: Vec::new(),
        }
    }
}

impl<T: Clone + Eq> FieldRegister<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_candidate(candidate: FieldCandidate<T>) -> MergeResult<Self> {
        let mut reg = Self {
            candidates: vec![candidate],
        };
        reg.normalize()?;
        Ok(reg)
    }

    pub fn from_candidates(candidates: Vec<FieldCandidate<T>>) -> MergeResult<Self> {
        let mut reg = Self { candidates };
        reg.normalize()?;
        Ok(reg)
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    pub fn candidates(&self) -> &[FieldCandidate<T>] {
        &self.candidates
    }

    pub fn validate(&self) -> MergeResult<()> {
        for candidate in &self.candidates {
            candidate.validate()?;
        }
        for (idx, a) in self.candidates.iter().enumerate() {
            for b in &self.candidates[idx + 1..] {
                if a.author == b.author && a != b {
                    return Err(MergeError::ConflictingDuplicateAuthor { author: a.author });
                }
            }
        }
        Ok(())
    }

    pub fn normalize(&mut self) -> MergeResult<()> {
        for candidate in &mut self.candidates {
            candidate.supersedes.normalize();
            candidate.validate()?;
        }

        // Canonical descending author order makes duplicate checking and output
        // deterministic regardless of arrival order.
        self.candidates.sort_by_key(|c| std::cmp::Reverse(c.author));

        let mut deduped: Vec<FieldCandidate<T>> = Vec::with_capacity(self.candidates.len());
        for candidate in self.candidates.drain(..) {
            if let Some(prev) = deduped.last() {
                if prev.author == candidate.author {
                    if *prev != candidate {
                        return Err(MergeError::ConflictingDuplicateAuthor {
                            author: candidate.author,
                        });
                    }
                    continue;
                }
            }
            deduped.push(candidate);
        }

        let surviving: Vec<FieldCandidate<T>> = deduped
            .iter()
            .enumerate()
            .filter(|(idx, candidate)| {
                !deduped
                    .iter()
                    .enumerate()
                    .any(|(other_idx, other)| other_idx != *idx && other.supersedes_candidate(candidate))
            })
            .map(|(_, candidate)| candidate.clone())
            .collect();

        self.candidates = surviving;
        Ok(())
    }

    /// Union-merge `other` into `self`, dropping superseded versions.
    ///
    /// Returns `Ok(true)` iff the normalized register state changed.
    pub fn merge_into(&mut self, other: &Self) -> MergeResult<bool> {
        other.validate()?;
        self.normalize()?;

        let mut combined = self.candidates.clone();
        combined.extend(other.candidates.iter().cloned());

        let mut merged = Self {
            candidates: combined,
        };
        merged.normalize()?;

        let changed = merged != *self;
        if changed {
            *self = merged;
        }
        Ok(changed)
    }

    pub fn merged(&self, other: &Self) -> MergeResult<Self> {
        let mut out = self.clone();
        out.merge_into(other)?;
        Ok(out)
    }

    /// Build the `supersedes` vector from a specific subset of observed
    /// candidates, including both their authoring pairs and their histories.
    pub fn supersedes_from(candidates: &[&FieldCandidate<T>]) -> VersionVector {
        let mut supersedes = VersionVector::new();
        for candidate in candidates {
            supersedes.merge_from(&candidate.supersedes);
            supersedes.insert(candidate.author);
        }
        supersedes
    }

    pub fn supersedes_all(&self) -> VersionVector {
        let refs: Vec<&FieldCandidate<T>> = self.candidates.iter().collect();
        Self::supersedes_from(&refs)
    }

    /// Author a new edit based ONLY on the specified `based_on` authoring pairs
    /// currently surviving in this register, leaving any other concurrent
    /// candidates unresolved. Returns `MissingBaseCandidate` if any requested
    /// base candidate is no longer present (e.g. superseded while a choice was
    /// displayed).
    pub fn author_based_on(
        &mut self,
        entity_id: &str,
        author: AuthoringPair,
        value: T,
        based_on: &[AuthoringPair],
    ) -> MergeResult<FieldCandidate<T>> {
        self.normalize()?;
        let mut used: Vec<FieldCandidate<T>> = Vec::with_capacity(based_on.len());
        for pair in based_on {
            let found = self
                .candidates
                .iter()
                .find(|c| c.author == *pair)
                .ok_or_else(|| MergeError::MissingBaseCandidate {
                    entity_id: entity_id.to_string(),
                    author: *pair,
                })?;
            used.push(found.clone());
        }
        self.author_from_candidates(author, value, &used)
    }

    /// Author a new edit using explicit saved `used_candidates` (and their
    /// causal histories), even if some of those candidates were already pruned
    /// from this register by a remote update (for example an open reading
    /// session whose initial candidate was superseded before its first turn).
    pub fn author_from_candidates(
        &mut self,
        author: AuthoringPair,
        value: T,
        used_candidates: &[FieldCandidate<T>],
    ) -> MergeResult<FieldCandidate<T>> {
        self.normalize()?;
        for candidate in used_candidates {
            candidate.validate()?;
        }
        let refs: Vec<&FieldCandidate<T>> = used_candidates.iter().collect();
        let supersedes = Self::supersedes_from(&refs);
        for existing in &self.candidates {
            if existing.author.writer == author.writer
                && (author.counter <= existing.author.counter
                    || !supersedes.contains(&existing.author))
            {
                return Err(MergeError::CausalOrderViolation {
                    author,
                    prior: existing.author,
                });
            }
        }
        let candidate = FieldCandidate::new(value, author, supersedes)?;
        let incoming = Self::from_candidate(candidate.clone())?;
        self.merge_into(&incoming)?;
        Ok(candidate)
    }

    /// Author a new edit superseding every candidate currently in the register.
    pub fn author_superseding_all(
        &mut self,
        author: AuthoringPair,
        value: T,
    ) -> MergeResult<FieldCandidate<T>> {
        self.normalize()?;
        let supersedes = self.supersedes_all();
        let candidate = FieldCandidate::new(value, author, supersedes)?;
        let incoming = Self::from_candidate(candidate.clone())?;
        self.merge_into(&incoming)?;
        Ok(candidate)
    }

    /// Group equal concurrent values into single display entries while keeping
    /// every surviving authoring pair. Groups are ordered descending by their
    /// greatest authoring pair.
    pub fn grouped_values(&self) -> Vec<ValueGroup<T>> {
        let mut sorted: Vec<&FieldCandidate<T>> = self.candidates.iter().collect();
        sorted.sort_by_key(|c| std::cmp::Reverse(c.author));

        let mut groups: Vec<ValueGroup<T>> = Vec::new();
        for candidate in sorted {
            if let Some(existing) = groups.iter_mut().find(|g| g.value == candidate.value) {
                existing.authors.push(candidate.author);
            } else {
                groups.push(ValueGroup {
                    value: candidate.value.clone(),
                    authors: vec![candidate.author],
                });
            }
        }
        groups
    }

    /// Return a register containing only candidates NOT covered by `covered`
    /// whenever at least one uncovered candidate exists; otherwise return
    /// `self` unchanged so unrelated metadata needed by a surviving record is
    /// retained.
    pub fn effective_register(&self, covered: Option<&VersionVector>) -> Self {
        let Some(vv) = covered else {
            return self.clone();
        };
        if vv.is_empty() {
            return self.clone();
        }
        let uncovered: Vec<FieldCandidate<T>> = self
            .candidates
            .iter()
            .filter(|c| !vv.contains(&c.author))
            .cloned()
            .collect();
        if uncovered.is_empty() {
            self.clone()
        } else {
            Self {
                candidates: uncovered,
            }
        }
    }

    /// Project a single scalar winner by greatest authoring pair (unsigned UUID
    /// bytes, then numeric counter).
    pub fn project_scalar(&self) -> Option<&T> {
        self.candidates
            .iter()
            .max_by_key(|c| c.author)
            .map(|c| &c.value)
    }
}
