//! Minimal immutable object provider interface and deterministic offline
//! simulator distinguishing local staging from remote confirmation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use uuid::Uuid;

use crate::sync::format::{ObjectKey, Sha256Digest};

use super::planner::stream_verify_and_optionally_copy_blob;

const STREAM_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug)]
struct SimulatorBackingDir(PathBuf);

impl SimulatorBackingDir {
    fn create() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("quill-sim-provider-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SimulatorBackingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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
    #[error("local source error for {key}: {detail}")]
    LocalSource { key: Box<ObjectKey>, detail: String },
}

pub type ProviderResult<T> = Result<T, ProviderError>;

/// Minimal object-level operations required by the offline publication
/// simulator and reader verification harness.
pub trait SyncObjectProvider {
    /// Create or idempotently retry an immutable object at `key`.
    ///
    /// Must reject divergent bytes at any occupied (staged or confirmed) key.
    fn put_immutable(&mut self, key: &ObjectKey, bytes: &[u8]) -> ProviderResult<PutOutcome>;

    /// Create or idempotently retry an immutable file-backed object at `key`,
    /// verifying its exact length, SHA-256 digest, and non-database header
    /// before staging. Real cloud providers and `SimulatedProvider` stream
    /// directly from `path` using bounded 64 KiB buffers without retaining the
    /// entire library in RAM.
    fn put_immutable_file(
        &mut self,
        key: &ObjectKey,
        path: &Path,
        expected: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        let _ = stream_verify_and_optionally_copy_blob(
            key,
            path,
            None,
            &expected.digest,
            expected.byte_length,
        )
        .map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: e.to_string(),
        })?;
        let bytes = fs::read(path).map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: format!("failed to read {}: {e}", path.display()),
        })?;
        self.put_immutable(key, &bytes)
    }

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

/// Payload custody inside `SimulatedProvider`: small fixture objects stay in
/// memory while file-backed uploads (`put_immutable_file`) stay on disk inside
/// a temporary simulator directory with bounded 64 KiB streaming I/O.
#[derive(Debug, Clone)]
enum PayloadBacking {
    InMemory(Vec<u8>),
    FileBacked(PathBuf),
}

impl PayloadBacking {
    fn read_all(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
        match self {
            Self::InMemory(bytes) => Ok(bytes.clone()),
            Self::FileBacked(path) => fs::read(path).map_err(|e| ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: format!("failed to read simulated backing file {}: {e}", path.display()),
            }),
        }
    }

    fn equals_with_meta(
        &self,
        self_meta: &ObjectMeta,
        other: &Self,
        other_meta: &ObjectMeta,
    ) -> bool {
        if self_meta != other_meta {
            return false;
        }
        match (self, other) {
            (Self::InMemory(a), Self::InMemory(b)) => a == b,
            (Self::FileBacked(a), Self::FileBacked(b)) => stream_files_equal(a, b),
            (Self::FileBacked(p), Self::InMemory(bytes))
            | (Self::InMemory(bytes), Self::FileBacked(p)) => stream_file_equals_slice(p, bytes),
        }
    }
}

fn stream_files_equal(a: &Path, b: &Path) -> bool {
    let (Ok(mut fa), Ok(mut fb)) = (File::open(a), File::open(b)) else {
        return false;
    };
    let mut buf_a = vec![0u8; STREAM_BUFFER_BYTES];
    let mut buf_b = vec![0u8; STREAM_BUFFER_BYTES];
    loop {
        let na = match fa.read(&mut buf_a) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if na == 0 {
            return matches!(fb.read(&mut buf_b[..1]), Ok(0));
        }
        if read_exact_or_short(&mut fb, &mut buf_b[..na]) != Some(na) {
            return false;
        }
        if buf_a[..na] != buf_b[..na] {
            return false;
        }
    }
}

fn stream_file_equals_slice(path: &Path, expected: &[u8]) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut offset = 0usize;
    loop {
        let n = match f.read(&mut buf) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n == 0 {
            return offset == expected.len();
        }
        let end = offset.saturating_add(n);
        if end > expected.len() || buf[..n] != expected[offset..end] {
            return false;
        }
        offset = end;
    }
}

fn read_exact_or_short(f: &mut File, mut buf: &mut [u8]) -> Option<usize> {
    let mut total = 0usize;
    while !buf.is_empty() {
        match f.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                let rest = buf;
                buf = &mut rest[n..];
            }
            Err(_) => return None,
        }
    }
    Some(total)
}

#[derive(Debug, Clone)]
struct StoredObject {
    payload: PayloadBacking,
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
    payload: PayloadBacking,
    meta: ObjectMeta,
    state: StagedState,
}

/// Deterministic provider simulator supporting:
/// - immutable create with separate local staging vs remote confirmation,
/// - bounded file-backed custody for `put_immutable_file` (never buffers large
///   book files in RAM) alongside lightweight in-memory buffers for small fixtures,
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
    backing_dir: Option<Arc<SimulatorBackingDir>>,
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

    /// Return true when `key` is stored on disk via `PayloadBacking::FileBacked`
    /// rather than held in RAM (for verifying bounded memory custody in tests).
    pub fn is_file_backed(&self, key: &ObjectKey) -> bool {
        self.confirmed
            .get(key)
            .is_some_and(|o| matches!(o.payload, PayloadBacking::FileBacked(_)))
            || self
                .staged
                .get(key)
                .is_some_and(|s| matches!(s.payload, PayloadBacking::FileBacked(_)))
    }

    fn ensure_backing_dir(&mut self, key: &ObjectKey) -> ProviderResult<PathBuf> {
        if let Some(ref dir) = self.backing_dir {
            return Ok(dir.path().to_path_buf());
        }
        let dir = SimulatorBackingDir::create().map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: format!("failed to create simulator backing dir: {e}"),
        })?;
        let path = dir.path().to_path_buf();
        self.backing_dir = Some(Arc::new(dir));
        Ok(path)
    }

    fn put_backing(
        &mut self,
        key: &ObjectKey,
        payload: PayloadBacking,
        attempted_meta: ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        if let Some(existing) = self.confirmed.get(key) {
            if existing
                .payload
                .equals_with_meta(&existing.meta, &payload, &attempted_meta)
            {
                if self
                    .staged
                    .get(key)
                    .is_some_and(|s| s.payload.equals_with_meta(&s.meta, &payload, &attempted_meta))
                {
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
            if existing
                .payload
                .equals_with_meta(&existing.meta, &payload, &attempted_meta)
            {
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
                                payload,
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
                payload,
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
        let incoming = PayloadBacking::InMemory(bytes);
        if let Some(existing) = self.confirmed.get(&key) {
            if existing
                .payload
                .equals_with_meta(&existing.meta, &incoming, &meta)
            {
                if self
                    .staged
                    .get(&key)
                    .is_some_and(|s| s.payload.equals_with_meta(&s.meta, &incoming, &meta))
                {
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
        if self
            .staged
            .get(&key)
            .is_some_and(|s| s.payload.equals_with_meta(&s.meta, &incoming, &meta))
        {
            self.staged.remove(&key);
        }
        let byte_length = meta.byte_length;
        self.confirmed.insert(
            key.clone(),
            StoredObject {
                payload: incoming,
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
                if existing
                    .payload
                    .equals_with_meta(&existing.meta, &staged.payload, &staged.meta)
                {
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
                    payload: staged.payload,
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
        self.put_backing(key, PayloadBacking::InMemory(bytes.to_vec()), attempted_meta)
    }

    fn put_immutable_file(
        &mut self,
        key: &ObjectKey,
        path: &Path,
        expected: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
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

        let dir = self.ensure_backing_dir(key)?;
        let tmp_dest = dir.join(format!("obj-{}.tmp", Uuid::new_v4()));
        let final_dest = dir.join(format!("obj-{}.bin", Uuid::new_v4()));
        let actual_meta = stream_verify_and_optionally_copy_blob(
            key,
            path,
            Some(&tmp_dest),
            &expected.digest,
            expected.byte_length,
        )
        .map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: e.to_string(),
        })?;
        fs::rename(&tmp_dest, &final_dest).map_err(|e| {
            let _ = fs::remove_file(&tmp_dest);
            ProviderError::LocalSource {
                key: Box::new(key.clone()),
                detail: format!("failed to store simulated file backing: {e}"),
            }
        })?;

        let outcome = self.put_backing(key, PayloadBacking::FileBacked(final_dest.clone()), actual_meta);
        if matches!(
            outcome,
            Ok(PutOutcome::AlreadyConfirmed { .. } | PutOutcome::AlreadyStaged { .. }) | Err(_)
        ) {
            let _ = fs::remove_file(&final_dest);
        }
        outcome
    }

    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
        if let Some(staged) = self.staged.get(key) {
            if let Some(confirmed) = self.confirmed.get(key) {
                if confirmed
                    .payload
                    .equals_with_meta(&confirmed.meta, &staged.payload, &staged.meta)
                {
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
        let Some(obj) = self.confirmed.get(key) else {
            return Err(ProviderError::NotFound {
                key: Box::new(key.clone()),
            });
        };
        obj.payload.read_all(key)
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
