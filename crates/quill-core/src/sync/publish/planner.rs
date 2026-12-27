//! Resumable offline publication planner, staging/confirmation tracker, and
//! complete-generation reader reconstruction over `SyncObjectProvider`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::sync::format::{
    check_blob_payload_allowed, decode_manifest, encode_writer_generation_with_mode,
    reconstruct_writer_generation, validate_generation, validate_merged_state_wire_invariants,
    BlobRef, ChunkRef, FormatError, LibraryId, LibraryManifest, ObjectKey, ProtectionMode,
    ReconstructedGeneration, Sha256Digest,
};
use crate::sync::merge::{MergeError, ReplicaState, WriterId};

use super::provider::{
    ConfirmationStatus, ObjectMeta, ProviderError, PutOutcome, SyncObjectProvider,
};

const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Explicit runtime boundary separating offline simulator execution from
/// production cloud transfer. Production transfer is not enabled yet and MUST
/// reject `ProtectionMode::UnencryptedTestDraft` fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationRuntimeMode {
    /// Offline simulator / test execution only.
    OfflineSimulator,
    /// Production runtime boundary (rejects `unencrypted_test_draft` fail-closed).
    Production,
}

/// Fail closed if a caller attempts to mix protection modes across runtime
/// boundaries (`unencrypted_test_draft` is strictly test-only for the offline
/// simulator; `provider_managed` is strictly for production-format runs).
pub fn validate_protection_mode_for_runtime(
    mode: ProtectionMode,
    runtime: PublicationRuntimeMode,
) -> PublishResult<()> {
    match (mode, runtime) {
        (ProtectionMode::UnencryptedTestDraft, PublicationRuntimeMode::OfflineSimulator) => Ok(()),
        (ProtectionMode::ProviderManaged, PublicationRuntimeMode::Production) => Ok(()),
        (ProtectionMode::UnencryptedTestDraft, PublicationRuntimeMode::Production) => {
            Err(PublishError::DraftProtectionModeRejectedOutsideSimulator)
        }
        (ProtectionMode::ProviderManaged, PublicationRuntimeMode::OfflineSimulator) => {
            Err(PublishError::ProductionProtectionModeRejectedInSimulator)
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PublishError {
    #[error("unencrypted_test_draft protection mode is test-only and rejected outside the offline simulator")]
    DraftProtectionModeRejectedOutsideSimulator,
    #[error("provider_managed protection mode is rejected inside the offline draft simulator (use PublicationRuntimeMode::Production)")]
    ProductionProtectionModeRejectedInSimulator,
    #[error("format error while planning publication: {0}")]
    Format(#[from] FormatError),
    #[error("previous manifest belongs to library {actual:?}, expected {expected:?}")]
    PreviousManifestLibraryMismatch { expected: String, actual: String },
    #[error("previous manifest belongs to writer {actual}, expected {expected}")]
    PreviousManifestWriterMismatch {
        expected: WriterId,
        actual: WriterId,
    },
    #[error("generation {actual} must be strictly greater than previous confirmed generation {previous}")]
    NonMonotonicGeneration { previous: u64, actual: u64 },
    #[error(
        "remote blob length mismatch for {digest}: catalog expects {expected} bytes, known remote has {actual} bytes"
    )]
    RemoteBlobLengthMismatch {
        digest: String,
        expected: u64,
        actual: u64,
    },
    #[error("missing local bytes for unconfirmed live blob {digest} ({byte_length} bytes)")]
    MissingLocalBlob { digest: String, byte_length: u64 },
    #[error(
        "local blob bytes corrupt for {digest}: expected {expected_length} bytes, actual {actual_digest} ({actual_length} bytes)"
    )]
    LocalBlobMismatch {
        digest: String,
        expected_length: u64,
        actual_digest: String,
        actual_length: u64,
    },
    #[error("competing writer already occupied manifest generation key {key}")]
    GenerationConflict {
        key: Box<ObjectKey>,
        existing: Box<ObjectMeta>,
        attempted: Box<ObjectMeta>,
    },
    #[error("occupied object key conflict at {key}")]
    OccupiedObjectConflict {
        key: Box<ObjectKey>,
        existing: Box<ObjectMeta>,
        attempted: Box<ObjectMeta>,
    },
    #[error(
        "confirmed metadata mismatch for {key}: expected {} ({} bytes), got {} ({} bytes)",
        expected.digest,
        expected.byte_length,
        actual.digest,
        actual.byte_length
    )]
    ConfirmationMetadataMismatch {
        key: Box<ObjectKey>,
        expected: Box<ObjectMeta>,
        actual: Box<ObjectMeta>,
    },
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("local blob I/O error for {digest}: {detail}")]
    LocalBlobIo { digest: String, detail: String },
}

pub type PublishResult<T> = Result<T, PublishError>;

/// Immutable payload source for one newly required blob in a publication plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobPayloadSource {
    /// Synthetic in-memory bytes (used by offline fixture tests).
    InMemory(Vec<u8>),
    /// Immutable file on disk (stream-verified without bulk RAM buffering).
    PinnedFile(PathBuf),
}

/// One newly required shared blob scheduled for upload in a `StreamingPublicationPlan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedBlob {
    pub key: ObjectKey,
    pub meta: ObjectMeta,
    pub source: BlobPayloadSource,
}

/// One immutable object scheduled for upload in a `PublicationPlan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedObject {
    pub key: ObjectKey,
    pub meta: ObjectMeta,
    pub bytes: Vec<u8>,
}

/// Streaming-friendly publication plan sharing the exact same planning logic as
/// `PublicationPlan` while allowing file-backed blob custody without loading
/// every library blob into memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingPublicationPlan {
    pub manifest: LibraryManifest,
    pub manifest_object: PlannedObject,
    pub blobs_to_upload: Vec<PlannedBlob>,
    pub chunks_to_upload: Vec<PlannedObject>,
    pub reused_blobs: Vec<BlobRef>,
    pub reused_chunks: Vec<ChunkRef>,
}

/// Stream a local blob file in bounded 64 KiB chunks, optionally writing an
/// independent copy to `dest_path`, while verifying its non-database magic
/// header, exact byte length, and exact SHA-256 digest in a single pass.
pub(crate) fn stream_verify_and_optionally_copy_blob(
    key: &ObjectKey,
    src_path: &Path,
    dest_path: Option<&Path>,
    expected_digest: &Sha256Digest,
    expected_length: u64,
) -> PublishResult<ObjectMeta> {
    let mut file = File::open(src_path).map_err(|e| PublishError::LocalBlobIo {
        digest: expected_digest.as_prefixed_str(),
        detail: format!("open {}: {e}", src_path.display()),
    })?;
    let mut output = match dest_path {
        Some(dst) => Some(File::create(dst).map_err(|e| PublishError::LocalBlobIo {
            digest: expected_digest.as_prefixed_str(),
            detail: format!("create {}: {e}", dst.display()),
        })?),
        None => None,
    };

    let run = (|| -> PublishResult<ObjectMeta> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
        let mut header_buf = Vec::with_capacity(32);
        let mut header_checked = false;
        let mut total_bytes: u64 = 0;

        loop {
            let n = file.read(&mut buf).map_err(|e| PublishError::LocalBlobIo {
                digest: expected_digest.as_prefixed_str(),
                detail: format!("read {}: {e}", src_path.display()),
            })?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            total_bytes = total_bytes
                .checked_add(n as u64)
                .ok_or_else(|| PublishError::LocalBlobIo {
                    digest: expected_digest.as_prefixed_str(),
                    detail: "byte length overflow".to_string(),
                })?;
            if total_bytes > expected_length {
                return Err(PublishError::LocalBlobMismatch {
                    digest: expected_digest.as_prefixed_str(),
                    expected_length,
                    actual_digest: "<exceeded-expected-length>".to_string(),
                    actual_length: total_bytes,
                });
            }
            if !header_checked {
                let need = 32usize.saturating_sub(header_buf.len());
                let take = need.min(slice.len());
                header_buf.extend_from_slice(&slice[..take]);
                if header_buf.len() >= 32 {
                    check_blob_payload_allowed(key, &header_buf)?;
                    header_checked = true;
                }
            }
            if let Some(ref mut out) = output {
                out.write_all(slice).map_err(|e| PublishError::LocalBlobIo {
                    digest: expected_digest.as_prefixed_str(),
                    detail: format!("write copy: {e}"),
                })?;
            }
            hasher.update(slice);
        }

        if !header_checked {
            check_blob_payload_allowed(key, &header_buf)?;
        }
        if let Some(ref mut out) = output {
            out.flush().map_err(|e| PublishError::LocalBlobIo {
                digest: expected_digest.as_prefixed_str(),
                detail: format!("flush copy: {e}"),
            })?;
        }

        let digest_hex = format!(
            "sha256:{}",
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        let actual_digest = Sha256Digest::parse_canonical(&digest_hex)?;
        if total_bytes != expected_length || actual_digest != *expected_digest {
            return Err(PublishError::LocalBlobMismatch {
                digest: expected_digest.as_prefixed_str(),
                expected_length,
                actual_digest: actual_digest.as_prefixed_str(),
                actual_length: total_bytes,
            });
        }

        Ok(ObjectMeta {
            byte_length: total_bytes,
            digest: actual_digest,
        })
    })();

    if run.is_err() {
        drop(output);
        if let Some(dst) = dest_path {
            let _ = fs::remove_file(dst);
        }
    }
    run
}

/// Stream-verify a local blob file in bounded 64 KiB chunks outside SQLite
/// write locks: checks non-database header, exact byte length, and exact SHA-256.
pub fn verify_blob_file_streaming(
    key: &ObjectKey,
    path: &Path,
    expected_digest: &Sha256Digest,
    expected_length: u64,
) -> PublishResult<ObjectMeta> {
    stream_verify_and_optionally_copy_blob(key, path, None, expected_digest, expected_length)
}

/// Core shared publication planner used by both offline fixture simulation and
/// durable SQLite publication.
///
/// - Reuses every unchanged chunk present in `previous_manifest`.
/// - Reuses every live blob present in `known_remote_blobs` without ever
///   invoking `resolve_missing_blob` (so a page turn never reads or stages
///   unchanged book or cover bytes, and a pending remote download never blocks
///   an unrelated local edit).
/// - Invokes `resolve_missing_blob` ONLY for live blobs absent from
///   `known_remote_blobs` and verifies each returned source's header, length,
///   and SHA-256 digest.
pub fn plan_publication_with_resolver<F>(
    library_id: &LibraryId,
    writer_id: WriterId,
    generation: u64,
    state: &ReplicaState,
    previous_manifest: Option<&LibraryManifest>,
    known_remote_blobs: &BTreeMap<Sha256Digest, u64>,
    resolve_missing_blob: F,
) -> PublishResult<StreamingPublicationPlan>
where
    F: FnMut(&BlobRef) -> PublishResult<Option<BlobPayloadSource>>,
{
    plan_publication_with_resolver_and_mode(
        library_id,
        writer_id,
        generation,
        state,
        previous_manifest,
        known_remote_blobs,
        ProtectionMode::UnencryptedTestDraft,
        resolve_missing_blob,
    )
}

/// Core shared publication planner parameterized by explicit `ProtectionMode`
/// so both `UnencryptedTestDraft` (offline simulator) and `ProviderManaged`
/// (production-format cloud path) share one exact staging, verification, and
/// retry implementation with zero mode mixing.
#[allow(clippy::too_many_arguments)]
pub fn plan_publication_with_resolver_and_mode<F>(
    library_id: &LibraryId,
    writer_id: WriterId,
    generation: u64,
    state: &ReplicaState,
    previous_manifest: Option<&LibraryManifest>,
    known_remote_blobs: &BTreeMap<Sha256Digest, u64>,
    protection_mode: ProtectionMode,
    mut resolve_missing_blob: F,
) -> PublishResult<StreamingPublicationPlan>
where
    F: FnMut(&BlobRef) -> PublishResult<Option<BlobPayloadSource>>,
{
    let generation = validate_generation(generation)?;
    if let Some(prev) = previous_manifest {
        if prev.library_id != *library_id {
            return Err(PublishError::PreviousManifestLibraryMismatch {
                expected: library_id.as_str().to_string(),
                actual: prev.library_id.as_str().to_string(),
            });
        }
        if prev.writer_id != writer_id {
            return Err(PublishError::PreviousManifestWriterMismatch {
                expected: writer_id,
                actual: prev.writer_id,
            });
        }
        if prev.protection_mode != protection_mode {
            return Err(FormatError::ProtectionModeMismatch {
                object_key: prev
                    .object_key()
                    .map(|k| k.as_str())
                    .unwrap_or_else(|_| "<previous-manifest>".to_string()),
                expected: protection_mode,
                actual: prev.protection_mode,
            }
            .into());
        }
        if generation <= prev.generation {
            return Err(PublishError::NonMonotonicGeneration {
                previous: prev.generation,
                actual: generation,
            });
        }
    }

    let encoded = encode_writer_generation_with_mode(
        library_id,
        writer_id,
        generation,
        state,
        protection_mode,
    )?;

    let prev_chunk_set: BTreeSet<(ObjectKey, Sha256Digest, u64)> = previous_manifest
        .map(|prev| {
            prev.chunks
                .all_refs()
                .into_iter()
                .map(|(_, _, r)| (r.object_key.clone(), r.digest.clone(), r.byte_length))
                .collect()
        })
        .unwrap_or_default();

    let mut chunks_to_upload = Vec::new();
    let mut reused_chunks = Vec::new();
    for encoded_chunk in encoded.chunks {
        let triple = (
            encoded_chunk.chunk_ref.object_key.clone(),
            encoded_chunk.chunk_ref.digest.clone(),
            encoded_chunk.chunk_ref.byte_length,
        );
        if prev_chunk_set.contains(&triple) {
            reused_chunks.push(encoded_chunk.chunk_ref);
        } else {
            chunks_to_upload.push(PlannedObject {
                key: encoded_chunk.chunk_ref.object_key,
                meta: ObjectMeta {
                    byte_length: encoded_chunk.chunk_ref.byte_length,
                    digest: encoded_chunk.chunk_ref.digest,
                },
                bytes: encoded_chunk.bytes,
            });
        }
    }
    chunks_to_upload.sort_by_key(|a| a.key.as_str());
    reused_chunks.sort_by_key(|a| a.object_key.as_str());

    let mut blobs_to_upload = Vec::new();
    let mut reused_blobs = Vec::new();
    for blob_ref in &encoded.manifest.blobs {
        if let Some(&known_len) = known_remote_blobs.get(&blob_ref.digest) {
            if known_len != blob_ref.byte_length {
                return Err(PublishError::RemoteBlobLengthMismatch {
                    digest: blob_ref.digest.as_prefixed_str(),
                    expected: blob_ref.byte_length,
                    actual: known_len,
                });
            }
            reused_blobs.push(blob_ref.clone());
            continue;
        }

        let Some(source) = resolve_missing_blob(blob_ref)? else {
            // Resolver verified the blob already exists remotely.
            reused_blobs.push(blob_ref.clone());
            continue;
        };

        let actual_meta = match &source {
            BlobPayloadSource::InMemory(bytes) => {
                let meta = ObjectMeta::from_bytes(bytes);
                if meta.byte_length != blob_ref.byte_length || meta.digest != blob_ref.digest {
                    return Err(PublishError::LocalBlobMismatch {
                        digest: blob_ref.digest.as_prefixed_str(),
                        expected_length: blob_ref.byte_length,
                        actual_digest: meta.digest.as_prefixed_str(),
                        actual_length: meta.byte_length,
                    });
                }
                check_blob_payload_allowed(&blob_ref.object_key, bytes)?;
                meta
            }
            BlobPayloadSource::PinnedFile(path) => verify_blob_file_streaming(
                &blob_ref.object_key,
                path,
                &blob_ref.digest,
                blob_ref.byte_length,
            )?,
        };

        blobs_to_upload.push(PlannedBlob {
            key: blob_ref.object_key.clone(),
            meta: actual_meta,
            source,
        });
    }
    blobs_to_upload.sort_by_key(|a| a.key.as_str());
    reused_blobs.sort_by_key(|a| a.object_key.as_str());

    let manifest_object = PlannedObject {
        key: encoded.manifest_key,
        meta: ObjectMeta {
            byte_length: encoded.manifest_bytes.len() as u64,
            digest: encoded.manifest_digest,
        },
        bytes: encoded.manifest_bytes,
    };

    Ok(StreamingPublicationPlan {
        manifest: encoded.manifest,
        manifest_object,
        blobs_to_upload,
        chunks_to_upload,
        reused_blobs,
        reused_chunks,
    })
}

/// Complete deterministic publication plan for one immutable writer generation.
///
/// Separates objects to upload (new local blobs, changed/new writer chunks, and
/// the new generation manifest) from unchanged chunks and already-confirmed
/// shared blobs that are reused without re-uploading or reading local bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationPlan {
    pub manifest: LibraryManifest,
    pub manifest_object: PlannedObject,
    pub blobs_to_upload: Vec<PlannedObject>,
    pub chunks_to_upload: Vec<PlannedObject>,
    pub reused_blobs: Vec<BlobRef>,
    pub reused_chunks: Vec<ChunkRef>,
}

impl PublicationPlan {
    pub fn total_upload_objects(&self) -> usize {
        self.blobs_to_upload.len() + self.chunks_to_upload.len() + 1
    }

    pub fn total_upload_bytes(&self) -> u64 {
        self.blobs_to_upload
            .iter()
            .chain(self.chunks_to_upload.iter())
            .chain(std::iter::once(&self.manifest_object))
            .map(|o| o.meta.byte_length)
            .sum()
    }

    pub fn total_reused_objects(&self) -> usize {
        self.reused_blobs.len() + self.reused_chunks.len()
    }
}

/// Build a real immutable publication plan for `(library_id, writer_id, generation)`.
///
/// - Reuses every unchanged chunk whose `(object_key, digest, byte_length)`
///   already appeared in `previous_manifest`.
/// - Reuses every live blob present in `known_remote_blobs` (including remote
///   books awaiting local download) without requiring local bytes.
/// - Requires verified local bytes ONLY for live blobs not yet in
///   `known_remote_blobs`.
/// - Preserves deleted book records in `catalog` without requiring their
///   never-uploaded or deleted blobs.
pub fn plan_publication(
    library_id: &LibraryId,
    writer_id: WriterId,
    generation: u64,
    state: &ReplicaState,
    previous_manifest: Option<&LibraryManifest>,
    known_remote_blobs: &BTreeMap<Sha256Digest, u64>,
    local_blobs: &BTreeMap<Sha256Digest, Vec<u8>>,
) -> PublishResult<PublicationPlan> {
    let streaming = plan_publication_with_resolver(
        library_id,
        writer_id,
        generation,
        state,
        previous_manifest,
        known_remote_blobs,
        |blob_ref| {
            let Some(bytes) = local_blobs.get(&blob_ref.digest) else {
                return Err(PublishError::MissingLocalBlob {
                    digest: blob_ref.digest.as_prefixed_str(),
                    byte_length: blob_ref.byte_length,
                });
            };
            Ok(Some(BlobPayloadSource::InMemory(bytes.clone())))
        },
    )?;

    let blobs_to_upload = streaming
        .blobs_to_upload
        .into_iter()
        .map(|b| match b.source {
            BlobPayloadSource::InMemory(bytes) => PlannedObject {
                key: b.key,
                meta: b.meta,
                bytes,
            },
            BlobPayloadSource::PinnedFile(_) => {
                unreachable!("in-memory resolver only returns InMemory sources")
            }
        })
        .collect();

    Ok(PublicationPlan {
        manifest: streaming.manifest,
        manifest_object: streaming.manifest_object,
        blobs_to_upload,
        chunks_to_upload: streaming.chunks_to_upload,
        reused_blobs: streaming.reused_blobs,
        reused_chunks: streaming.reused_chunks,
    })
}

/// Per-object local staging vs remote confirmation state tracked by
/// `PublicationSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectUploadState {
    NotStarted,
    Staged { transfer_id: u64 },
    Failed { reason: String },
    Confirmed,
}

/// Aggregate publication status distinguishing local staging from remote confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishStatus {
    NotStarted,
    /// All required objects are staged (or confirmed), awaiting remote confirmation.
    StagedPendingConfirmation,
    /// One or more objects failed staging or remote confirmation and must be retried.
    NeedsRetry,
    /// Manifest and every new referenced blob and chunk are remotely confirmed.
    Confirmed,
    /// Another writer already occupied the manifest generation key with divergent bytes.
    GenerationConflict,
}

/// Snapshot of a `PublicationSession`'s staging and confirmation progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishProgress {
    pub status: PublishStatus,
    pub total_objects: usize,
    pub staged_objects: usize,
    pub confirmed_objects: usize,
    pub failed_objects: usize,
    pub manifest_state: ObjectUploadState,
}

/// Stateful driver executing one `PublicationPlan` against a `SyncObjectProvider`.
///
/// Stages new blobs and chunks BEFORE staging the manifest, supports idempotent
/// retries after transient failures, and never declares `Confirmed` until the
/// manifest and EVERY newly uploaded dependency are remotely confirmed with
/// verified length and digest.
#[derive(Debug, Clone)]
pub struct PublicationSession {
    plan: PublicationPlan,
    object_states: BTreeMap<ObjectKey, ObjectUploadState>,
    conflict: bool,
}

impl PublicationSession {
    pub fn new(plan: PublicationPlan) -> Self {
        let mut object_states = BTreeMap::new();
        for obj in plan
            .blobs_to_upload
            .iter()
            .chain(plan.chunks_to_upload.iter())
            .chain(std::iter::once(&plan.manifest_object))
        {
            object_states.insert(obj.key.clone(), ObjectUploadState::NotStarted);
        }
        Self {
            plan,
            object_states,
            conflict: false,
        }
    }

    pub fn plan(&self) -> &PublicationPlan {
        &self.plan
    }

    pub fn object_state(&self, key: &ObjectKey) -> Option<&ObjectUploadState> {
        self.object_states.get(key)
    }

    /// Stage all pending or previously failed dependencies first, then stage the
    /// manifest once every dependency is at least staged or already confirmed.
    pub fn stage_pending<P: SyncObjectProvider>(
        &mut self,
        provider: &mut P,
    ) -> PublishResult<PublishProgress> {
        if self.conflict {
            return Ok(self.progress());
        }

        let mut all_deps_ready = true;
        for obj in self
            .plan
            .blobs_to_upload
            .iter()
            .chain(self.plan.chunks_to_upload.iter())
        {
            let already_ready = matches!(
                self.object_states.get(&obj.key),
                Some(ObjectUploadState::Staged { .. } | ObjectUploadState::Confirmed)
            );
            if already_ready {
                continue;
            }
            match provider.put_immutable(&obj.key, &obj.bytes) {
                Ok(PutOutcome::Staged { transfer_id, meta })
                | Ok(PutOutcome::AlreadyStaged { transfer_id, meta }) => {
                    check_expected_meta(&obj.key, &obj.meta, &meta)?;
                    self.object_states
                        .insert(obj.key.clone(), ObjectUploadState::Staged { transfer_id });
                }
                Ok(PutOutcome::AlreadyConfirmed { meta }) => {
                    check_expected_meta(&obj.key, &obj.meta, &meta)?;
                    self.object_states
                        .insert(obj.key.clone(), ObjectUploadState::Confirmed);
                }
                Err(ProviderError::Transient { reason, .. }) => {
                    self.object_states
                        .insert(obj.key.clone(), ObjectUploadState::Failed { reason });
                    all_deps_ready = false;
                }
                Err(ProviderError::OccupiedKeyConflict {
                    key,
                    existing,
                    attempted,
                }) => {
                    return Err(PublishError::OccupiedObjectConflict {
                        key,
                        existing,
                        attempted,
                    });
                }
                Err(other) => return Err(PublishError::Provider(other)),
            }
        }

        if all_deps_ready {
            let manifest_obj = &self.plan.manifest_object;
            let already_ready = matches!(
                self.object_states.get(&manifest_obj.key),
                Some(ObjectUploadState::Staged { .. } | ObjectUploadState::Confirmed)
            );
            if !already_ready {
                match provider.put_immutable(&manifest_obj.key, &manifest_obj.bytes) {
                    Ok(PutOutcome::Staged { transfer_id, meta })
                    | Ok(PutOutcome::AlreadyStaged { transfer_id, meta }) => {
                        check_expected_meta(&manifest_obj.key, &manifest_obj.meta, &meta)?;
                        self.object_states.insert(
                            manifest_obj.key.clone(),
                            ObjectUploadState::Staged { transfer_id },
                        );
                    }
                    Ok(PutOutcome::AlreadyConfirmed { meta }) => {
                        check_expected_meta(&manifest_obj.key, &manifest_obj.meta, &meta)?;
                        self.object_states
                            .insert(manifest_obj.key.clone(), ObjectUploadState::Confirmed);
                    }
                    Err(ProviderError::Transient { reason, .. }) => {
                        self.object_states
                            .insert(manifest_obj.key.clone(), ObjectUploadState::Failed { reason });
                    }
                    Err(ProviderError::OccupiedKeyConflict {
                        key,
                        existing,
                        attempted,
                    }) => {
                        self.conflict = true;
                        self.object_states.insert(
                            (*key).clone(),
                            ObjectUploadState::Failed {
                                reason: "competing generation conflict".to_string(),
                            },
                        );
                        return Err(PublishError::GenerationConflict {
                            key,
                            existing,
                            attempted,
                        });
                    }
                    Err(other) => return Err(PublishError::Provider(other)),
                }
            }
        }

        Ok(self.progress())
    }

    /// Observe remote confirmation status for EVERY planned upload object
    /// (blobs, chunks, and manifest).
    ///
    /// Reordered confirmation (for example manifest confirming before a chunk
    /// or blob) keeps the session `StagedPendingConfirmation` or `NeedsRetry`
    /// until the final dependency is remotely confirmed. If any object remains
    /// unstaged (`NotStarted`) or `Failed` after partial progress, reports
    /// `NeedsRetry` rather than waiting forever on confirmation.
    pub fn poll_confirmation<P: SyncObjectProvider>(
        &mut self,
        provider: &P,
    ) -> PublishResult<PublishProgress> {
        if self.conflict {
            return Ok(self.progress());
        }

        for obj in self
            .plan
            .blobs_to_upload
            .iter()
            .chain(self.plan.chunks_to_upload.iter())
            .chain(std::iter::once(&self.plan.manifest_object))
        {
            match provider.confirmation_status(&obj.key)? {
                ConfirmationStatus::Missing => {
                    if !matches!(
                        self.object_states.get(&obj.key),
                        Some(ObjectUploadState::Failed { .. })
                    ) {
                        self.object_states
                            .insert(obj.key.clone(), ObjectUploadState::NotStarted);
                    }
                }
                ConfirmationStatus::Staged { transfer_id, meta } => {
                    check_expected_meta(&obj.key, &obj.meta, &meta)?;
                    self.object_states
                        .insert(obj.key.clone(), ObjectUploadState::Staged { transfer_id });
                }
                ConfirmationStatus::Confirmed { meta } => {
                    if meta != obj.meta {
                        if obj.key == self.plan.manifest_object.key {
                            self.conflict = true;
                            return Err(PublishError::GenerationConflict {
                                key: Box::new(obj.key.clone()),
                                existing: Box::new(meta),
                                attempted: Box::new(obj.meta.clone()),
                            });
                        }
                        return Err(PublishError::ConfirmationMetadataMismatch {
                            key: Box::new(obj.key.clone()),
                            expected: Box::new(obj.meta.clone()),
                            actual: Box::new(meta),
                        });
                    }
                    self.object_states
                        .insert(obj.key.clone(), ObjectUploadState::Confirmed);
                }
                ConfirmationStatus::Failed { reason, .. } => {
                    if obj.key == self.plan.manifest_object.key {
                        if let Some(remote_meta) = provider.head(&obj.key)? {
                            if remote_meta != obj.meta {
                                self.conflict = true;
                                return Err(PublishError::GenerationConflict {
                                    key: Box::new(obj.key.clone()),
                                    existing: Box::new(remote_meta),
                                    attempted: Box::new(obj.meta.clone()),
                                });
                            }
                        }
                    }
                    self.object_states
                        .insert(obj.key.clone(), ObjectUploadState::Failed { reason });
                }
            }
        }

        Ok(self.progress())
    }

    pub fn progress(&self) -> PublishProgress {
        let total_objects = self.object_states.len();
        let mut staged_objects = 0usize;
        let mut confirmed_objects = 0usize;
        let mut failed_objects = 0usize;
        let mut not_started = 0usize;

        for state in self.object_states.values() {
            match state {
                ObjectUploadState::NotStarted => not_started += 1,
                ObjectUploadState::Staged { .. } => staged_objects += 1,
                ObjectUploadState::Failed { .. } => failed_objects += 1,
                ObjectUploadState::Confirmed => confirmed_objects += 1,
            }
        }

        let manifest_state = self
            .object_states
            .get(&self.plan.manifest_object.key)
            .cloned()
            .unwrap_or(ObjectUploadState::NotStarted);

        let status = if self.conflict {
            PublishStatus::GenerationConflict
        } else if confirmed_objects == total_objects {
            PublishStatus::Confirmed
        } else if not_started == total_objects {
            PublishStatus::NotStarted
        } else if failed_objects > 0 || not_started > 0 {
            PublishStatus::NeedsRetry
        } else {
            PublishStatus::StagedPendingConfirmation
        };

        PublishProgress {
            status,
            total_objects,
            staged_objects,
            confirmed_objects,
            failed_objects,
            manifest_state,
        }
    }
}

fn check_expected_meta(
    key: &ObjectKey,
    expected: &ObjectMeta,
    actual: &ObjectMeta,
) -> PublishResult<()> {
    if expected != actual {
        return Err(PublishError::ConfirmationMetadataMismatch {
            key: Box::new(key.clone()),
            expected: Box::new(expected.clone()),
            actual: Box::new(actual.clone()),
        });
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Reader-side reconstruction helpers over SyncObjectProvider
// -----------------------------------------------------------------------------

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReconstructError {
    #[error("format validation error: {0}")]
    Format(#[from] FormatError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("merge error: {0}")]
    Merge(#[from] MergeError),
}

pub type ReconstructResult<T> = Result<T, ReconstructError>;

/// Result of scanning a writer's visible manifests from newest to oldest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestGenerationScan {
    pub selected: Option<ReconstructedGeneration>,
    /// Newer manifest keys skipped ONLY because one or more referenced chunks
    /// were not yet visible (partial visibility).
    pub skipped_incomplete: Vec<(ObjectKey, String)>,
}

/// Reconstruct one specific manifest key from already-fetched verified
/// `manifest_bytes`, fetching only its referenced chunks from `provider`.
pub(crate) fn reconstruct_generation_from_manifest_bytes<P: SyncObjectProvider>(
    provider: &P,
    expected_library: &LibraryId,
    expected_writer: Option<WriterId>,
    manifest_key: &ObjectKey,
    manifest_bytes: &[u8],
) -> ReconstructResult<ReconstructedGeneration> {
    let mut provider_err: Option<ProviderError> = None;
    let result = reconstruct_writer_generation(
        expected_library,
        expected_writer,
        manifest_key,
        manifest_bytes,
        |chunk_key| match provider.get(chunk_key) {
            Ok(bytes) => Some(bytes),
            Err(ProviderError::NotFound { .. }) => None,
            Err(err) => {
                provider_err = Some(err);
                None
            }
        },
    );
    if let Some(err) = provider_err {
        return Err(ReconstructError::Provider(err));
    }
    Ok(result?)
}

/// Reconstruct one specific manifest key from `provider`.
pub fn reconstruct_generation_from_provider<P: SyncObjectProvider>(
    provider: &P,
    expected_library: &LibraryId,
    expected_writer: Option<WriterId>,
    manifest_key: &ObjectKey,
) -> ReconstructResult<ReconstructedGeneration> {
    let manifest_bytes = provider.get(manifest_key)?;
    reconstruct_generation_from_manifest_bytes(
        provider,
        expected_library,
        expected_writer,
        manifest_key,
        &manifest_bytes,
    )
}

/// Select and reconstruct the newest verified COMPLETE metadata generation for
/// `(library_id, writer_id)`, returning the exact verified manifest bytes and
/// digest used for reconstruction so callers never perform a second unchecked
/// GET for receipt persistence.
#[allow(clippy::type_complexity)]
pub(crate) fn reconstruct_latest_complete_generation_with_bytes<P: SyncObjectProvider>(
    provider: &P,
    library_id: &LibraryId,
    writer_id: WriterId,
    cached_manifests: &BTreeMap<ObjectKey, Vec<u8>>,
    expected_protection_mode: Option<ProtectionMode>,
) -> ReconstructResult<(
    LatestGenerationScan,
    Option<(ObjectKey, Vec<u8>, Sha256Digest)>,
)> {
    let prefix = ObjectKey::writer_manifests_prefix(library_id, writer_id);
    let mut manifests = provider.list_prefix(&prefix)?;
    manifests.sort_by_key(|a| std::cmp::Reverse(a.key.as_str()));

    let mut skipped_incomplete = Vec::new();
    for entry in manifests {
        let manifest_bytes = if let Some(cached) = cached_manifests.get(&entry.key) {
            cached.clone()
        } else {
            match provider.get(&entry.key) {
                Ok(bytes) => bytes,
                Err(ProviderError::NotFound { key }) => {
                    skipped_incomplete.push((entry.key, key.as_str()));
                    continue;
                }
                Err(err) => return Err(ReconstructError::Provider(err)),
            }
        };
        let actual_meta = ObjectMeta::from_bytes(&manifest_bytes);
        if actual_meta.byte_length != entry.meta.byte_length {
            return Err(ReconstructError::Format(FormatError::ByteLengthMismatch {
                object_key: entry.key.as_str(),
                expected: entry.meta.byte_length,
                actual: actual_meta.byte_length,
            }));
        }
        if actual_meta.digest != entry.meta.digest {
            return Err(ReconstructError::Format(FormatError::DigestMismatch {
                object_key: entry.key.as_str(),
                expected: entry.meta.digest.as_prefixed_str(),
                actual: actual_meta.digest.as_prefixed_str(),
            }));
        }
        // Fail closed on format/protection_mode mismatch BEFORE attempting chunk
        // reconstruction or skipping past a newer generation!
        let decoded_manifest =
            decode_manifest(library_id, Some(writer_id), &entry.key, &manifest_bytes)?;
        if let Some(expected_mode) = expected_protection_mode {
            if decoded_manifest.protection_mode != expected_mode {
                return Err(ReconstructError::Format(
                    FormatError::ProtectionModeMismatch {
                        object_key: entry.key.as_str(),
                        expected: expected_mode,
                        actual: decoded_manifest.protection_mode,
                    },
                ));
            }
        }
        match reconstruct_generation_from_manifest_bytes(
            provider,
            library_id,
            Some(writer_id),
            &entry.key,
            &manifest_bytes,
        ) {
            Ok(reconstructed) => {
                return Ok((
                    LatestGenerationScan {
                        selected: Some(reconstructed),
                        skipped_incomplete,
                    },
                    Some((entry.key, manifest_bytes, actual_meta.digest)),
                ));
            }
            Err(ReconstructError::Format(FormatError::MissingChunk { object_key })) => {
                skipped_incomplete.push((entry.key, object_key));
            }
            Err(fatal) => return Err(fatal),
        }
    }

    Ok((
        LatestGenerationScan {
            selected: None,
            skipped_incomplete,
        },
        None,
    ))
}

/// Select and reconstruct the newest verified COMPLETE metadata generation for
/// `(library_id, writer_id)`.
///
/// - Partial visibility (manifest visible while a referenced chunk is still
///   invisible/missing) skips that incomplete generation and keeps the newest
///   prior verified complete generation.
/// - Unsupported format versions, unsupported protection modes, corrupt bytes,
///   cross-library/cross-writer objects, and malformed payloads fail closed
///   immediately without silently downgrading.
pub fn reconstruct_latest_complete_generation<P: SyncObjectProvider>(
    provider: &P,
    library_id: &LibraryId,
    writer_id: WriterId,
) -> ReconstructResult<LatestGenerationScan> {
    let (scan, _) = reconstruct_latest_complete_generation_with_bytes(
        provider,
        library_id,
        writer_id,
        &BTreeMap::new(),
        None,
    )?;
    Ok(scan)
}

/// Reconstruct the merged full-library `ReplicaState` across all discovered
/// writers in `library_id`, using each writer's newest complete generation.
pub fn reconstruct_library_view<P: SyncObjectProvider>(
    provider: &P,
    library_id: &LibraryId,
) -> ReconstructResult<(ReplicaState, BTreeMap<WriterId, LatestGenerationScan>)> {
    reconstruct_library_view_with_mode(provider, library_id, None)
}

/// Reconstruct the merged full-library `ReplicaState` across all discovered
/// writers in `library_id`, failing closed if ANY visible manifest across any
/// writer (not just the newest complete generation) or any chunk of a selected
/// generation mismatches `expected_protection_mode`.
pub fn reconstruct_library_view_with_mode<P: SyncObjectProvider>(
    provider: &P,
    library_id: &LibraryId,
    expected_protection_mode: Option<ProtectionMode>,
) -> ReconstructResult<(ReplicaState, BTreeMap<WriterId, LatestGenerationScan>)> {
    let prefix = format!("v2/libraries/{}/writers/", library_id.as_str());
    let listed = provider.list_prefix(&prefix)?;

    let mut writers = BTreeSet::new();
    let mut cached_manifests: BTreeMap<ObjectKey, Vec<u8>> = BTreeMap::new();
    for item in listed {
        if let ObjectKey::Manifest {
            library_id: ref key_lib,
            writer_id,
            ..
        } = item.key
        {
            if key_lib == library_id {
                writers.insert(writer_id);
                if let Some(expected_mode) = expected_protection_mode {
                    let bytes = match provider.get(&item.key) {
                        Ok(b) => b,
                        Err(ProviderError::NotFound { .. }) => continue,
                        Err(err) => return Err(ReconstructError::Provider(err)),
                    };
                    let actual_meta = ObjectMeta::from_bytes(&bytes);
                    if actual_meta.byte_length != item.meta.byte_length {
                        return Err(ReconstructError::Format(FormatError::ByteLengthMismatch {
                            object_key: item.key.as_str(),
                            expected: item.meta.byte_length,
                            actual: actual_meta.byte_length,
                        }));
                    }
                    if actual_meta.digest != item.meta.digest {
                        return Err(ReconstructError::Format(FormatError::DigestMismatch {
                            object_key: item.key.as_str(),
                            expected: item.meta.digest.as_prefixed_str(),
                            actual: actual_meta.digest.as_prefixed_str(),
                        }));
                    }
                    let decoded =
                        decode_manifest(library_id, Some(writer_id), &item.key, &bytes)?;
                    if decoded.protection_mode != expected_mode {
                        return Err(ReconstructError::Format(
                            FormatError::ProtectionModeMismatch {
                                object_key: item.key.as_str(),
                                expected: expected_mode,
                                actual: decoded.protection_mode,
                            },
                        ));
                    }
                    cached_manifests.insert(item.key, bytes);
                }
            }
        }
    }

    let mut merged = ReplicaState::new();
    let mut scans = BTreeMap::new();
    for writer_id in writers {
        let (scan, _) = reconstruct_latest_complete_generation_with_bytes(
            provider,
            library_id,
            writer_id,
            &cached_manifests,
            expected_protection_mode,
        )?;
        if let Some(ref gen_state) = scan.selected {
            merged.merge_into(&gen_state.state)?;
        }
        scans.insert(writer_id, scan);
    }
    merged.normalize()?;
    validate_merged_state_wire_invariants(&merged)?;

    Ok((merged, scans))
}
