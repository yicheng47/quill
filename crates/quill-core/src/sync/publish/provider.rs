//! Minimal immutable object provider interface and deterministic offline
//! simulator distinguishing local staging from remote confirmation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use thiserror::Error;

use crate::sync::format::{ObjectKey, Sha256Digest};

/// Verified size and SHA-256 metadata of one stored or staged object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    pub byte_length: u64,
    pub digest: Sha256Digest,
}

impl ObjectMeta {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            byte_length: bytes.len() as u64,
            digest: Sha256Digest::from_bytes(bytes),
        }
    }
}

/// Summary entry returned by `list_prefix`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectSummary {
    pub key: ObjectKey,
    pub meta: ObjectMeta,
}

/// Outcome of an immutable object upload request.
///
/// Explicitly separates locally staged transfers from remotely confirmed
/// objects so callers never treat a local write as remote durability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    /// Bytes were accepted into local staging and still await remote confirmation.
    Staged { transfer_id: u64, meta: ObjectMeta },
    /// Identical bytes were already locally staged at this key (idempotent retry).
    AlreadyStaged { transfer_id: u64, meta: ObjectMeta },
    /// Identical bytes are already remotely confirmed at this key (idempotent retry).
    AlreadyConfirmed { meta: ObjectMeta },
}

/// Remote confirmation state observed for a single object key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationStatus {
    /// Key is neither staged nor remotely confirmed (or not yet visible).
    Missing,
    /// Object is staged locally and still awaiting remote confirmation.
    Staged { transfer_id: u64, meta: ObjectMeta },
    /// Object is remotely confirmed with verified byte length and SHA-256 digest.
    Confirmed { meta: ObjectMeta },
    /// Previously staged upload failed remotely and must be retried.
    Failed { transfer_id: u64, reason: String },
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProviderError {
    #[error(
        "occupied immutable key {key} already holds divergent bytes (existing: {} / {} bytes, attempted: {} / {} bytes)",
        existing.digest,
        existing.byte_length,
        attempted.digest,
        attempted.byte_length
    )]
    OccupiedKeyConflict {
        key: Box<ObjectKey>,
        existing: Box<ObjectMeta>,
        attempted: Box<ObjectMeta>,
    },
    #[error("object not found or not visible: {key}")]
    NotFound { key: Box<ObjectKey> },
    #[error("transient provider failure for {key}: {reason}")]
    Transient { key: Box<ObjectKey>, reason: String },
    #[error("invalid list prefix: {prefix:?}")]
    InvalidPrefix { prefix: String },
}

pub type ProviderResult<T> = Result<T, ProviderError>;

/// Minimal object-level operations required by the offline publication
/// simulator and reader verification harness.
pub trait SyncObjectProvider {
    /// Create or idempotently retry an immutable object at `key`.
    ///
    /// Must reject divergent bytes at any occupied (staged or confirmed) key.
    fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome>;

    /// Observe whether `key` is missing, locally staged, failed, or remotely confirmed.
    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus>;

    /// Inspect metadata of a visible, remotely confirmed object without reading its body.
    fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>>;

    /// Read raw bytes of a visible, remotely confirmed object.
    fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>>;

    /// List visible, remotely confirmed objects under `prefix` in ascending key order.
    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>>;
}

/// Deterministic outcome when driving a confirmation event on `SimulatedProvider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    /// Newly transitioned a locally staged object to remotely confirmed.
    Confirmed,
    /// Confirmation arrived for a staged object whose exact bytes were already confirmed.
    AlreadyConfirmed,
    /// Repeated confirmation delivered for a key already confirmed remotely.
    RepeatedConfirmation,
}

/// Audit log record emitted by `SimulatedProvider` for deterministic assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderOp {
    PutStaged {
        key: ObjectKey,
        transfer_id: u64,
        byte_length: u64,
    },
    PutAlreadyStaged {
        key: ObjectKey,
        transfer_id: u64,
    },
    PutAlreadyConfirmed {
        key: ObjectKey,
    },
    PutConflict {
        key: ObjectKey,
    },
    PutTransientFailure {
        key: ObjectKey,
        reason: String,
    },
    Confirmed {
        key: ObjectKey,
        action: ConfirmAction,
    },
    ConfirmConflict {
        key: ObjectKey,
    },
    StagedFailed {
        key: ObjectKey,
        reason: String,
    },
    InjectedRemote {
        key: ObjectKey,
        byte_length: u64,
    },
}

#[derive(Debug, Clone)]
struct StoredObject {
    bytes: Vec<u8>,
    meta: ObjectMeta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StagedState {
    Pending,
    Failed(String),
}

#[derive(Debug, Clone)]
struct StagedObject {
    transfer_id: u64,
    bytes: Vec<u8>,
    meta: ObjectMeta,
    state: StagedState,
}

/// Deterministic in-memory provider simulator supporting:
/// - immutable create with separate local staging vs remote confirmation,
/// - idempotent retries of identical bytes,
/// - strict rejection of divergent bytes at occupied keys (both immediate and
///   concurrent staged races),
/// - partial read/list visibility (`hide_key` / `reveal_key`),
/// - delayed, failed, repeated, and reordered confirmations,
/// - remote peer object injection (`inject_remote_object`).
#[derive(Debug, Default, Clone)]
pub struct SimulatedProvider {
    confirmed: BTreeMap<ObjectKey, StoredObject>,
    staged: BTreeMap<ObjectKey, StagedObject>,
    hidden_from_reads: BTreeSet<ObjectKey>,
    next_put_failures: BTreeMap<ObjectKey, VecDeque<String>>,
    next_transfer_id: u64,
    ops: Vec<ProviderOp>,
}

impl SimulatedProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the full deterministic operation log.
    pub fn ops(&self) -> &[ProviderOp] {
        &self.ops
    }

    /// Clear only the audit operation log (leaves stored/staged state intact).
    pub fn clear_ops(&mut self) {
        self.ops.clear();
    }

    /// Keys that actually uploaded fresh bytes into staging since the last `clear_ops`.
    pub fn newly_staged_keys(&self) -> Vec<ObjectKey> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                ProviderOp::PutStaged { key, .. } => Some(key.clone()),
                _ => None,
            })
            .collect()
    }

    /// Total bytes uploaded via `PutStaged` since the last `clear_ops`.
    pub fn newly_staged_bytes(&self) -> u64 {
        self.ops
            .iter()
            .filter_map(|op| match op {
                ProviderOp::PutStaged { byte_length, .. } => Some(*byte_length),
                _ => None,
            })
            .sum()
    }

    /// Queue a deterministic transient failure for the next `put_immutable` on `key`.
    pub fn fail_next_put(&mut self, key: ObjectKey, reason: impl Into<String>) {
        self.next_put_failures
            .entry(key)
            .or_default()
            .push_back(reason.into());
    }

    /// Hide a remotely confirmed key from `get`, `head`, and `list_prefix` to
    /// simulate partial visibility across cloud listings and reads.
    pub fn hide_key(&mut self, key: ObjectKey) {
        self.hidden_from_reads.insert(key);
    }

    /// Reveal a previously hidden key to `get`, `head`, and `list_prefix`.
    pub fn reveal_key(&mut self, key: &ObjectKey) -> bool {
        self.hidden_from_reads.remove(key)
    }

    /// Simulate another device independently confirming an immutable object on
    /// the remote provider (bypassing this device's local staging).
    ///
    /// Rejects divergent bytes if `key` is already remotely confirmed.
    pub fn inject_remote_object(
        &mut self,
        key: ObjectKey,
        bytes: Vec<u8>,
    ) -> ProviderResult<ObjectMeta> {
        let meta = ObjectMeta::from_bytes(&bytes);
        if let Some(existing) = self.confirmed.get(&key) {
            if existing.bytes == bytes {
                if self.staged.get(&key).is_some_and(|s| s.bytes == bytes) {
                    self.staged.remove(&key);
                }
                return Ok(existing.meta.clone());
            }
            return Err(ProviderError::OccupiedKeyConflict {
                key: Box::new(key),
                existing: Box::new(existing.meta.clone()),
                attempted: Box::new(meta),
            });
        }
        // Reconcile any local staged (pending or failed) entry with identical
        // bytes so peer confirmation does not leave a stale failure shadowing
        // the confirmed remote object; keep divergent staged entries intact so
        // competing-generation conflicts still trigger.
        if self.staged.get(&key).is_some_and(|s| s.bytes == bytes) {
            self.staged.remove(&key);
        }
        let byte_length = meta.byte_length;
        self.confirmed.insert(
            key.clone(),
            StoredObject {
                bytes,
                meta: meta.clone(),
            },
        );
        self.ops.push(ProviderOp::InjectedRemote { key, byte_length });
        Ok(meta)
    }

    /// Confirm a single locally staged object remotely.
    ///
    /// Repeated confirmation on an already-confirmed key is an idempotent no-op.
    /// If another writer confirmed divergent bytes at `key` while this object
    /// was staged, fails closed with `OccupiedKeyConflict` without overwriting
    /// the remote object.
    pub fn confirm_key(&mut self, key: &ObjectKey) -> ProviderResult<ConfirmAction> {
        if let Some(staged) = self.staged.get(key).cloned() {
            if staged.state != StagedState::Pending {
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason: "cannot confirm a failed staged transfer before retry".to_string(),
                });
            }
            if let Some(existing) = self.confirmed.get(key) {
                if existing.bytes == staged.bytes {
                    self.staged.remove(key);
                    self.ops.push(ProviderOp::Confirmed {
                        key: key.clone(),
                        action: ConfirmAction::AlreadyConfirmed,
                    });
                    return Ok(ConfirmAction::AlreadyConfirmed);
                }
                let conflict_reason = format!(
                    "occupied key conflict at {}: remote digest {} differs from staged {}",
                    key, existing.meta.digest, staged.meta.digest
                );
                if let Some(entry) = self.staged.get_mut(key) {
                    entry.state = StagedState::Failed(conflict_reason);
                }
                self.ops.push(ProviderOp::ConfirmConflict { key: key.clone() });
                return Err(ProviderError::OccupiedKeyConflict {
                    key: Box::new(key.clone()),
                    existing: Box::new(existing.meta.clone()),
                    attempted: Box::new(staged.meta),
                });
            }

            self.staged.remove(key);
            self.confirmed.insert(
                key.clone(),
                StoredObject {
                    bytes: staged.bytes,
                    meta: staged.meta,
                },
            );
            self.ops.push(ProviderOp::Confirmed {
                key: key.clone(),
                action: ConfirmAction::Confirmed,
            });
            return Ok(ConfirmAction::Confirmed);
        }

        if self.confirmed.contains_key(key) {
            self.ops.push(ProviderOp::Confirmed {
                key: key.clone(),
                action: ConfirmAction::RepeatedConfirmation,
            });
            return Ok(ConfirmAction::RepeatedConfirmation);
        }

        Err(ProviderError::NotFound {
            key: Box::new(key.clone()),
        })
    }

    /// Confirm keys in an explicit caller-defined order (including out-of-order
    /// and repeated keys).
    pub fn confirm_in_order(&mut self, keys: &[ObjectKey]) -> ProviderResult<Vec<ConfirmAction>> {
        let mut actions = Vec::with_capacity(keys.len());
        for key in keys {
            actions.push(self.confirm_key(key)?);
        }
        Ok(actions)
    }

    /// Confirm every currently pending staged key in deterministic ascending key order.
    pub fn confirm_all_staged(&mut self) -> ProviderResult<usize> {
        let pending: Vec<ObjectKey> = self
            .staged
            .iter()
            .filter(|(_, s)| s.state == StagedState::Pending)
            .map(|(k, _)| k.clone())
            .collect();
        let count = pending.len();
        for key in pending {
            let _ = self.confirm_key(&key)?;
        }
        Ok(count)
    }

    /// Mark a pending locally staged transfer as failed remotely.
    pub fn fail_staged(
        &mut self,
        key: &ObjectKey,
        reason: impl Into<String>,
    ) -> ProviderResult<()> {
        let Some(entry) = self.staged.get_mut(key) else {
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        };
        let reason = reason.into();
        entry.state = StagedState::Failed(reason.clone());
        self.ops.push(ProviderOp::StagedFailed {
            key: key.clone(),
            reason,
        });
        Ok(())
    }

    /// Return all remotely confirmed keys (including hidden ones) for test inspection.
    pub fn confirmed_keys(&self) -> Vec<ObjectKey> {
        self.confirmed.keys().cloned().collect()
    }

    /// Return all currently staged (unconfirmed) keys for test inspection.
    pub fn pending_staged_keys(&self) -> Vec<ObjectKey> {
        self.staged
            .iter()
            .filter(|(_, s)| s.state == StagedState::Pending)
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn alloc_transfer_id(&mut self) -> u64 {
        self.next_transfer_id += 1;
        self.next_transfer_id
    }
}

impl SyncObjectProvider for SimulatedProvider {
    fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome> {
        if let Some(queue) = self.next_put_failures.get_mut(key) {
            if let Some(reason) = queue.pop_front() {
                if queue.is_empty() {
                    self.next_put_failures.remove(key);
                }
                self.ops.push(ProviderOp::PutTransientFailure {
                    key: key.clone(),
                    reason: reason.clone(),
                });
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason,
                });
            }
        }

        let attempted_meta = ObjectMeta::from_bytes(bytes);

        if let Some(existing) = self.confirmed.get(key) {
            if existing.bytes == bytes {
                if self.staged.get(key).is_some_and(|s| s.bytes == bytes) {
                    self.staged.remove(key);
                }
                self.ops.push(ProviderOp::PutAlreadyConfirmed { key: key.clone() });
                return Ok(PutOutcome::AlreadyConfirmed {
                    meta: existing.meta.clone(),
                });
            }
            self.ops.push(ProviderOp::PutConflict { key: key.clone() });
            return Err(ProviderError::OccupiedKeyConflict {
                key: Box::new(key.clone()),
                existing: Box::new(existing.meta.clone()),
                attempted: Box::new(attempted_meta),
            });
        }

        if let Some(existing) = self.staged.get(key) {
            if existing.bytes == bytes {
                match existing.state {
                    StagedState::Pending => {
                        let transfer_id = existing.transfer_id;
                        let meta = existing.meta.clone();
                        self.ops.push(ProviderOp::PutAlreadyStaged {
                            key: key.clone(),
                            transfer_id,
                        });
                        return Ok(PutOutcome::AlreadyStaged { transfer_id, meta });
                    }
                    StagedState::Failed(_) => {
                        let transfer_id = self.alloc_transfer_id();
                        let byte_length = attempted_meta.byte_length;
                        self.staged.insert(
                            key.clone(),
                            StagedObject {
                                transfer_id,
                                bytes: bytes.to_vec(),
                                meta: attempted_meta.clone(),
                                state: StagedState::Pending,
                            },
                        );
                        self.ops.push(ProviderOp::PutStaged {
                            key: key.clone(),
                            transfer_id,
                            byte_length,
                        });
                        return Ok(PutOutcome::Staged {
                            transfer_id,
                            meta: attempted_meta,
                        });
                    }
                }
            }
            let existing_meta = existing.meta.clone();
            self.ops.push(ProviderOp::PutConflict { key: key.clone() });
            return Err(ProviderError::OccupiedKeyConflict {
                key: Box::new(key.clone()),
                existing: Box::new(existing_meta),
                attempted: Box::new(attempted_meta),
            });
        }

        let transfer_id = self.alloc_transfer_id();
        let byte_length = attempted_meta.byte_length;
        self.staged.insert(
            key.clone(),
            StagedObject {
                transfer_id,
                bytes: bytes.to_vec(),
                meta: attempted_meta.clone(),
                state: StagedState::Pending,
            },
        );
        self.ops.push(ProviderOp::PutStaged {
            key: key.clone(),
            transfer_id,
            byte_length,
        });
        Ok(PutOutcome::Staged {
            transfer_id,
            meta: attempted_meta,
        })
    }

    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
        if let Some(staged) = self.staged.get(key) {
            if let Some(confirmed) = self.confirmed.get(key) {
                if confirmed.bytes == staged.bytes {
                    return Ok(ConfirmationStatus::Confirmed {
                        meta: confirmed.meta.clone(),
                    });
                }
            }
            return match &staged.state {
                StagedState::Pending => Ok(ConfirmationStatus::Staged {
                    transfer_id: staged.transfer_id,
                    meta: staged.meta.clone(),
                }),
                StagedState::Failed(reason) => Ok(ConfirmationStatus::Failed {
                    transfer_id: staged.transfer_id,
                    reason: reason.clone(),
                }),
            };
        }
        if let Some(confirmed) = self.confirmed.get(key) {
            return Ok(ConfirmationStatus::Confirmed {
                meta: confirmed.meta.clone(),
            });
        }
        Ok(ConfirmationStatus::Missing)
    }

    fn head(&self, key: &ObjectKey) -> ProviderResult<Option<ObjectMeta>> {
        if self.hidden_from_reads.contains(key) {
            return Ok(None);
        }
        Ok(self.confirmed.get(key).map(|obj| obj.meta.clone()))
    }

    fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
        if self.hidden_from_reads.contains(key) {
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        }
        self.confirmed
            .get(key)
            .map(|obj| obj.bytes.clone())
            .ok_or_else(|| ProviderError::NotFound {
                key: Box::new(key.clone()),
            })
    }

    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
        if prefix.is_empty() || !prefix.is_ascii() || prefix.contains("..") || prefix.contains('\\')
        {
            return Err(ProviderError::InvalidPrefix {
                prefix: prefix.to_string(),
            });
        }
        let mut results: Vec<ObjectSummary> = self
            .confirmed
            .iter()
            .filter(|(k, _)| !self.hidden_from_reads.contains(*k) && k.as_str().starts_with(prefix))
            .map(|(k, v)| ObjectSummary {
                key: k.clone(),
                meta: v.meta.clone(),
            })
            .collect();
        results.sort_by_key(|a| a.key.as_str());
        Ok(results)
    }
}
