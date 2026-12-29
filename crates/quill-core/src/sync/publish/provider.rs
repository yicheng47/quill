//! Minimal immutable object provider interface and deterministic offline
//! simulator distinguishing local staging from remote confirmation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use thiserror::Error;
use uuid::Uuid;

use crate::sync::format::{LibraryId, ObjectKey, ProtectionMode, Sha256Digest};

use super::planner::{stream_verify_and_optionally_copy_blob, PublicationRuntimeMode};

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

    /// Stream raw bytes of a visible, remotely confirmed object directly into
    /// `dest` using bounded buffers. Returns the exact number of bytes written.
    fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
        let bytes = self.get(key)?;
        let mut out = File::create(dest).map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: format!("failed to create {}: {e}", dest.display()),
        })?;
        out.write_all(&bytes).map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: format!("failed to write {}: {e}", dest.display()),
        })?;
        out.flush().map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: format!("failed to flush {}: {e}", dest.display()),
        })?;
        Ok(bytes.len() as u64)
    }

    /// List visible, remotely confirmed objects under `prefix` in ascending key order.
    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>>;

    /// Delete one remotely confirmed object at `key` (used strictly by safe
    /// local-writer manifest/chunk pruning). Returns `Ok(true)` if an object
    /// was deleted, or `Ok(false)` if already absent.
    fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool>;

    /// Verify that `visible_confirmed_manifests` is the COMPLETE set of live
    /// confirmed manifests under `writer_prefix` (with no hidden, omitted, or
    /// unseen manifests) and that every live in-flight staged manifest under
    /// `writer_prefix` is accounted for in `accounted_staged_manifests` with
    /// exact matching metadata.
    ///
    /// Defaults conservatively to `Ok(false)` so providers that cannot prove
    /// complete writer manifest coverage skip destructive pruning safely.
    fn verify_complete_writer_manifest_coverage(
        &self,
        _writer_prefix: &str,
        _visible_confirmed_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
        _accounted_staged_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
    ) -> ProviderResult<bool> {
        Ok(false)
    }

    /// Returns `true` when the provider observed unresolved remote placeholders,
    /// evicted/dataless items, or incomplete listings under `library_prefix` so
    /// reconciliation must not claim complete convergence or advance
    /// `last_verified_sync_at`. Defaults to `false` for the offline simulator.
    fn has_unresolved_placeholders(&self, _library_prefix: &str) -> bool {
        false
    }

    /// Returns `true` when the provider observed unconfirmed/in-flight remote
    /// objects under `library_prefix` that have not yet finished uploading.
    /// Defaults to `false` for the offline simulator.
    fn has_unconfirmed_objects(&self, _library_prefix: &str) -> bool {
        false
    }

    /// Returns `Some(reason)` when container enumeration or item status
    /// inspection under `library_prefix` (or sibling library discovery) was
    /// incomplete, omitted entries, or hit canonical `item_state`/conflict
    /// errors. Preserves healthy reads while blocking unsafe publication and
    /// preventing `verified_complete` / `last_verified_sync_at` from advancing.
    fn unresolved_discovery_reason(&self, _library_prefix: &str) -> Option<String> {
        None
    }

    /// Discover sibling library IDs present in the same cloud container under
    /// `v2/libraries/` other than the provider's bound library. Never auto-joins
    /// or merges sibling libraries; non-empty results report ambiguity and block
    /// claiming cross-library sync completion.
    fn discover_sibling_libraries(&self) -> ProviderResult<Vec<LibraryId>> {
        Ok(Vec::new())
    }

    /// Validate that this provider implementation allows `protection_mode` under
    /// `runtime_mode`. Production cloud adapters such as `IcloudProvider` reject
    /// `UnencryptedTestDraft` and `OfflineSimulator` fail-closed before any
    /// destination binding or binary upload.
    fn validate_runtime_and_protection_mode(
        &self,
        _protection_mode: ProtectionMode,
        _runtime_mode: PublicationRuntimeMode,
    ) -> ProviderResult<()> {
        Ok(())
    }

    /// Attach (or clear with `None`) an external cooperative cancellation flag
    /// checked alongside the provider's own cancellation flag before and inside
    /// coordinated object operations.
    fn set_external_cancellation_flag(&self, _flag: Option<Arc<AtomicBool>>) {}
}

/// Request and byte counters captured by `SimulatedProvider` for repeatable
/// transfer benchmarks and reuse assertions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProviderMetrics {
    pub put_requests: u64,
    pub put_bytes: u64,
    pub get_requests: u64,
    pub get_bytes: u64,
    pub head_requests: u64,
    pub list_requests: u64,
    pub list_entries_returned: u64,
    pub confirmation_status_requests: u64,
    pub delete_requests: u64,
    pub read_keys: Vec<(ObjectKey, u64)>,
    pub put_keys: Vec<(ObjectKey, u64)>,
}

impl ProviderMetrics {
    pub fn total_requests(&self) -> u64 {
        self.put_requests
            + self.get_requests
            + self.head_requests
            + self.list_requests
            + self.confirmation_status_requests
            + self.delete_requests
    }

    pub fn total_bytes(&self) -> u64 {
        self.put_bytes + self.get_bytes
    }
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
    Deleted {
        key: ObjectKey,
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

    fn write_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
        let mut out = File::create(dest).map_err(|e| ProviderError::LocalSource {
            key: Box::new(key.clone()),
            detail: format!("failed to create {}: {e}", dest.display()),
        })?;
        match self {
            Self::InMemory(bytes) => {
                out.write_all(bytes).map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to write {}: {e}", dest.display()),
                })?;
                out.flush().map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to flush {}: {e}", dest.display()),
                })?;
                Ok(bytes.len() as u64)
            }
            Self::FileBacked(path) => {
                let mut input = File::open(path).map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to open simulated backing file {}: {e}", path.display()),
                })?;
                let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
                let mut total = 0u64;
                loop {
                    let n = input.read(&mut buf).map_err(|e| ProviderError::LocalSource {
                        key: Box::new(key.clone()),
                        detail: format!("failed to read simulated backing file {}: {e}", path.display()),
                    })?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n]).map_err(|e| ProviderError::LocalSource {
                        key: Box::new(key.clone()),
                        detail: format!("failed to write {}: {e}", dest.display()),
                    })?;
                    total += n as u64;
                }
                out.flush().map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to flush {}: {e}", dest.display()),
                })?;
                Ok(total)
            }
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
struct SimulatedReadState {
    metrics: ProviderMetrics,
    next_get_failures: BTreeMap<ObjectKey, VecDeque<String>>,
    next_get_corruptions: BTreeMap<ObjectKey, VecDeque<Vec<u8>>>,
    next_list_failures: BTreeMap<String, VecDeque<String>>,
}

/// Deterministic provider simulator supporting:
/// - immutable create with separate local staging vs remote confirmation,
/// - bounded file-backed custody for `put_immutable_file` and `get_to_file`
///   (never buffers large book files in RAM) alongside lightweight in-memory
///   buffers for small fixtures,
/// - idempotent retries of identical bytes,
/// - strict rejection of divergent bytes at occupied keys (both immediate and
///   concurrent staged races),
/// - partial read/list visibility (`hide_key` / `reveal_key`, `omit_from_list`),
/// - delayed, failed, repeated, reordered, and corrupted objects/listings,
/// - safe object deletion (`delete`) for local-writer pruning tests,
/// - deterministic request and byte metrics (`metrics` / `reset_metrics`),
/// - remote peer object injection (`inject_remote_object`).
#[derive(Debug, Default)]
pub struct SimulatedProvider {
    confirmed: BTreeMap<ObjectKey, StoredObject>,
    staged: BTreeMap<ObjectKey, StagedObject>,
    hidden_from_reads: BTreeSet<ObjectKey>,
    omitted_from_list: BTreeSet<ObjectKey>,
    list_order_reversed: bool,
    list_duplicate_entries: bool,
    extra_list_entries: BTreeMap<String, Vec<ObjectSummary>>,
    next_put_failures: BTreeMap<ObjectKey, VecDeque<String>>,
    next_delete_failures: BTreeMap<ObjectKey, VecDeque<String>>,
    next_transfer_id: u64,
    ops: Vec<ProviderOp>,
    backing_dir: Option<Arc<SimulatorBackingDir>>,
    read_state: Mutex<SimulatedReadState>,
}

impl Clone for SimulatedProvider {
    fn clone(&self) -> Self {
        let rs = self
            .read_state
            .lock()
            .expect("simulated read_state mutex")
            .clone();
        Self {
            confirmed: self.confirmed.clone(),
            staged: self.staged.clone(),
            hidden_from_reads: self.hidden_from_reads.clone(),
            omitted_from_list: self.omitted_from_list.clone(),
            list_order_reversed: self.list_order_reversed,
            list_duplicate_entries: self.list_duplicate_entries,
            extra_list_entries: self.extra_list_entries.clone(),
            next_put_failures: self.next_put_failures.clone(),
            next_delete_failures: self.next_delete_failures.clone(),
            next_transfer_id: self.next_transfer_id,
            ops: self.ops.clone(),
            backing_dir: self.backing_dir.clone(),
            read_state: Mutex::new(rs),
        }
    }
}

impl SimulatedProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot deterministic request and byte counters collected since
    /// creation or the last `reset_metrics`.
    pub fn metrics(&self) -> ProviderMetrics {
        self.read_state
            .lock()
            .expect("simulated read_state mutex")
            .metrics
            .clone()
    }

    /// Reset request and byte counters without modifying stored objects or faults.
    pub fn reset_metrics(&self) {
        self.read_state
            .lock()
            .expect("simulated read_state mutex")
            .metrics = ProviderMetrics::default();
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

    /// Queue a deterministic transient failure for the next `get` / `get_to_file` on `key`.
    pub fn fail_next_get(&self, key: ObjectKey, reason: impl Into<String>) {
        self.read_state
            .lock()
            .expect("simulated read_state mutex")
            .next_get_failures
            .entry(key)
            .or_default()
            .push_back(reason.into());
    }

    /// Queue corrupted bytes to be returned by the next `get` / `get_to_file` on `key`
    /// while leaving stored metadata unchanged (tests reader verification).
    pub fn corrupt_next_get(&self, key: ObjectKey, corrupt_bytes: Vec<u8>) {
        self.read_state
            .lock()
            .expect("simulated read_state mutex")
            .next_get_corruptions
            .entry(key)
            .or_default()
            .push_back(corrupt_bytes);
    }

    /// Replace the stored confirmed payload bytes for `key` WITHOUT updating its
    /// advertised `meta` (simulates silent bit-rot or forged storage).
    pub fn corrupt_stored_payload(&mut self, key: &ObjectKey, corrupt_bytes: Vec<u8>) -> bool {
        if let Some(obj) = self.confirmed.get_mut(key) {
            obj.payload = PayloadBacking::InMemory(corrupt_bytes);
            true
        } else {
            false
        }
    }

    /// Queue a deterministic transient failure for the next `list_prefix` matching `prefix`.
    pub fn fail_next_list_prefix(&self, prefix: impl Into<String>, reason: impl Into<String>) {
        self.read_state
            .lock()
            .expect("simulated read_state mutex")
            .next_list_failures
            .entry(prefix.into())
            .or_default()
            .push_back(reason.into());
    }

    /// Queue a deterministic transient failure for the next `delete` on `key`.
    pub fn fail_next_delete(&mut self, key: ObjectKey, reason: impl Into<String>) {
        self.next_delete_failures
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

    /// Omit a remotely confirmed key from `list_prefix` only (still readable
    /// via `head`/`get`), simulating partial or stale cloud listings.
    pub fn omit_from_list(&mut self, key: ObjectKey) {
        self.omitted_from_list.insert(key);
    }

    /// Restore a key previously omitted from `list_prefix`.
    pub fn restore_to_list(&mut self, key: &ObjectKey) -> bool {
        self.omitted_from_list.remove(key)
    }

    /// Configure `list_prefix` to return entries in reverse order (tests order independence).
    pub fn set_list_order_reversed(&mut self, reversed: bool) {
        self.list_order_reversed = reversed;
    }

    /// Configure `list_prefix` to emit duplicate entries (tests deduplication).
    pub fn set_list_duplicate_entries(&mut self, duplicate: bool) {
        self.list_duplicate_entries = duplicate;
    }

    /// Inject a synthetic extra `ObjectSummary` into `list_prefix(prefix)` (for
    /// testing duplicate conflicting summaries or cross-library listing injection).
    pub fn inject_extra_list_entry(&mut self, prefix: impl Into<String>, summary: ObjectSummary) {
        self.extra_list_entries
            .entry(prefix.into())
            .or_default()
            .push(summary);
    }

    /// Clear injected extra list entries for `prefix`.
    pub fn clear_extra_list_entries(&mut self, prefix: &str) {
        self.extra_list_entries.remove(prefix);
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
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.put_requests += 1;
        }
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
        let outcome = self.put_backing(key, PayloadBacking::InMemory(bytes.to_vec()), attempted_meta);
        if let Ok(PutOutcome::Staged { ref meta, .. }) = outcome {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.put_bytes += meta.byte_length;
            rs.metrics.put_keys.push((key.clone(), meta.byte_length));
        }
        outcome
    }

    fn put_immutable_file(
        &mut self,
        key: &ObjectKey,
        path: &Path,
        expected: &ObjectMeta,
    ) -> ProviderResult<PutOutcome> {
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.put_requests += 1;
        }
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
        if let Ok(PutOutcome::Staged { ref meta, .. }) = outcome {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.put_bytes += meta.byte_length;
            rs.metrics.put_keys.push((key.clone(), meta.byte_length));
        }
        if matches!(
            outcome,
            Ok(PutOutcome::AlreadyConfirmed { .. } | PutOutcome::AlreadyStaged { .. }) | Err(_)
        ) {
            let _ = fs::remove_file(&final_dest);
        }
        outcome
    }

    fn confirmation_status(&self, key: &ObjectKey) -> ProviderResult<ConfirmationStatus> {
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.confirmation_status_requests += 1;
        }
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
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.head_requests += 1;
        }
        if self.hidden_from_reads.contains(key) {
            return Ok(None);
        }
        Ok(self.confirmed.get(key).map(|obj| obj.meta.clone()))
    }

    fn get(&self, key: &ObjectKey) -> ProviderResult<Vec<u8>> {
        let (injected_err, injected_corrupt) = {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.get_requests += 1;
            let err = rs.next_get_failures.get_mut(key).and_then(|q| q.pop_front());
            if rs.next_get_failures.get(key).is_some_and(VecDeque::is_empty) {
                rs.next_get_failures.remove(key);
            }
            let corrupt = if err.is_none() {
                let c = rs.next_get_corruptions.get_mut(key).and_then(|q| q.pop_front());
                if rs.next_get_corruptions.get(key).is_some_and(VecDeque::is_empty) {
                    rs.next_get_corruptions.remove(key);
                }
                c
            } else {
                None
            };
            (err, corrupt)
        };
        if let Some(reason) = injected_err {
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason,
            });
        }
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
        let bytes = match injected_corrupt {
            Some(corrupt) => corrupt,
            None => obj.payload.read_all(key)?,
        };
        let len = bytes.len() as u64;
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.get_bytes += len;
            rs.metrics.read_keys.push((key.clone(), len));
        }
        Ok(bytes)
    }

    fn get_to_file(&self, key: &ObjectKey, dest: &Path) -> ProviderResult<u64> {
        let (injected_err, injected_corrupt) = {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.get_requests += 1;
            let err = rs.next_get_failures.get_mut(key).and_then(|q| q.pop_front());
            if rs.next_get_failures.get(key).is_some_and(VecDeque::is_empty) {
                rs.next_get_failures.remove(key);
            }
            let corrupt = if err.is_none() {
                let c = rs.next_get_corruptions.get_mut(key).and_then(|q| q.pop_front());
                if rs.next_get_corruptions.get(key).is_some_and(VecDeque::is_empty) {
                    rs.next_get_corruptions.remove(key);
                }
                c
            } else {
                None
            };
            (err, corrupt)
        };
        if let Some(reason) = injected_err {
            return Err(ProviderError::Transient {
                key: Box::new(key.clone()),
                reason,
            });
        }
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
        let len = match injected_corrupt {
            Some(corrupt) => {
                let mut out = File::create(dest).map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to create {}: {e}", dest.display()),
                })?;
                out.write_all(&corrupt).map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to write {}: {e}", dest.display()),
                })?;
                out.flush().map_err(|e| ProviderError::LocalSource {
                    key: Box::new(key.clone()),
                    detail: format!("failed to flush {}: {e}", dest.display()),
                })?;
                corrupt.len() as u64
            }
            None => obj.payload.write_to_file(key, dest)?,
        };
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.get_bytes += len;
            rs.metrics.read_keys.push((key.clone(), len));
        }
        Ok(len)
    }

    fn list_prefix(&self, prefix: &str) -> ProviderResult<Vec<ObjectSummary>> {
        if prefix.is_empty() || !prefix.is_ascii() || prefix.contains("..") || prefix.contains('\\')
        {
            return Err(ProviderError::InvalidPrefix {
                prefix: prefix.to_string(),
            });
        }
        let injected_err = {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.list_requests += 1;
            let err = rs
                .next_list_failures
                .get_mut(prefix)
                .and_then(|q| q.pop_front());
            if rs
                .next_list_failures
                .get(prefix)
                .is_some_and(VecDeque::is_empty)
            {
                rs.next_list_failures.remove(prefix);
            }
            err
        };
        if let Some(reason) = injected_err {
            return Err(ProviderError::Transient {
                key: Box::new(ObjectKey::parse(
                    "v2/libraries/list-prefix/blobs/sha256-0000000000000000000000000000000000000000000000000000000000000000",
                ).expect("static sentinel key")),
                reason: format!("list_prefix({prefix}): {reason}"),
            });
        }
        let mut results: Vec<ObjectSummary> = self
            .confirmed
            .iter()
            .filter(|(k, _)| {
                !self.hidden_from_reads.contains(*k)
                    && !self.omitted_from_list.contains(*k)
                    && k.as_str().starts_with(prefix)
            })
            .map(|(k, v)| ObjectSummary {
                key: k.clone(),
                meta: v.meta.clone(),
            })
            .collect();
        if let Some(extras) = self.extra_list_entries.get(prefix) {
            results.extend(extras.iter().cloned());
        }
        results.sort_by_key(|a| a.key.as_str());
        if self.list_order_reversed {
            results.reverse();
        }
        if self.list_duplicate_entries {
            let dup = results.clone();
            results.extend(dup);
        }
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.list_entries_returned += results.len() as u64;
        }
        Ok(results)
    }

    fn delete(&mut self, key: &ObjectKey) -> ProviderResult<bool> {
        {
            let mut rs = self.read_state.lock().expect("simulated read_state mutex");
            rs.metrics.delete_requests += 1;
        }
        if let Some(queue) = self.next_delete_failures.get_mut(key) {
            if let Some(reason) = queue.pop_front() {
                if queue.is_empty() {
                    self.next_delete_failures.remove(key);
                }
                return Err(ProviderError::Transient {
                    key: Box::new(key.clone()),
                    reason,
                });
            }
        }
        let existed = self.confirmed.remove(key).is_some();
        self.hidden_from_reads.remove(key);
        self.omitted_from_list.remove(key);
        if existed {
            self.ops.push(ProviderOp::Deleted { key: key.clone() });
        }
        Ok(existed)
    }

    fn verify_complete_writer_manifest_coverage(
        &self,
        writer_prefix: &str,
        visible_confirmed_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
        accounted_staged_manifests: &BTreeMap<ObjectKey, ObjectMeta>,
    ) -> ProviderResult<bool> {
        if writer_prefix.is_empty()
            || !writer_prefix.is_ascii()
            || writer_prefix.contains("..")
            || writer_prefix.contains('\\')
        {
            return Err(ProviderError::InvalidPrefix {
                prefix: writer_prefix.to_string(),
            });
        }
        // Collect ALL confirmed manifests under `writer_prefix` regardless of
        // `hidden_from_reads` or `omitted_from_list`.
        let mut actual_confirmed: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
        for (key, obj) in &self.confirmed {
            if matches!(key, ObjectKey::Manifest { .. }) && key.as_str().starts_with(writer_prefix)
            {
                actual_confirmed.insert(key.clone(), obj.meta.clone());
            }
        }
        if actual_confirmed != *visible_confirmed_manifests {
            return Ok(false);
        }
        // Fail closed if ANY live staged manifest under `writer_prefix` is
        // unaccounted for or carries divergent metadata.
        for (key, staged) in &self.staged {
            if matches!(key, ObjectKey::Manifest { .. })
                && key.as_str().starts_with(writer_prefix)
                && matches!(staged.state, StagedState::Pending)
                && accounted_staged_manifests.get(key) != Some(&staged.meta)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
