//! Multi-writer remote receive, compatibility & fork verification, delta-chunk
//! reuse, and single-transaction atomic merge + visible projection + receipt +
//! download-queue commit (#370 M3c).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::db::Db;
use crate::error::AppError;
use crate::sync::capture::{
    list_dirty_revisions_on, load_replica_state_on, persist_replica_state_on,
};
use crate::sync::format::{
    decode_annotations_chunk, decode_manifest, decode_reading_state_chunk,
    reconstruct_writer_generation, validate_merged_state_wire_invariants, FormatError, LibraryId,
    LibraryManifest, ObjectKey, Sha256Digest,
};
use crate::sync::identity::{load_local_state_opt_on, rotate_writer_identity_with};
use crate::sync::merge::{ReplicaState, WriterId};
use crate::sync::publish::{
    check_not_aborted, compute_state_fingerprint, delete_staged_rows_in_tx,
    detect_relayed_writer_fork, ensure_no_live_unsuperseded_abandoned_manifest,
    is_exact_staged_manifest_in_flight, load_staged_generation_summary_on,
    load_writer_confirmed_ceiling_and_abandoned_on, merge_remote_branch_in_tx,
    observe_and_confirm_staged_with_abort, pause_destination_unsupported,
    plan_remote_compatibility_and_forks, record_abandoned_receipt_in_tx, record_remote_blobs_in_tx,
    remove_owned_pinned_files, replica_state_is_empty, validate_protection_mode_for_runtime,
    verify_active_binding_on, BindingToken, ConfirmOutcome, DestinationKey, DurablePublishError,
    ObjectMeta, ObjectSummary, ProviderError, PublicationRuntimeMode, RemoteCheckOutcome,
    SyncObjectProvider, VerifiedRemoteBranch,
};

use super::downloads::{
    remove_owned_staged_downloads, sync_download_queue_in_tx, InstallBoundary, InstallBoundaryHook,
};
use super::project::{
    apply_projection_in_tx, inspect_local_assets, unlink_deleted_book_files_after_commit,
    AffectedIds, LocalAssetInspection,
};
use super::{
    ensure_reconcile_schema_ready_on, AssetKind, ReconcileError, ReconcileResult,
    WriterReceiveState,
};

const MAX_RECEIVE_CONCURRENCY_RETRIES: usize = 3;

/// Summary of one multi-writer remote receive pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiveOutcome {
    pub remote_check: RemoteCheckOutcome,
    pub applied_writers: Vec<(WriterId, u64)>,
    pub incomplete_writers: Vec<(WriterId, u64, String)>,
    pub relayed_fork_rotated_from: Option<WriterId>,
    pub affected: AffectedIds,
    pub queued_downloads: usize,
    pub used_delta_chunk_fast_path: bool,
    /// Unrelated peer manifest keys whose `provider.get` hit a transient error
    /// during compatibility preflight. Non-empty blocks unsafe local
    /// publication while allowing healthy peer writers to be received.
    pub transient_peer_manifest_errors: Vec<(ObjectKey, String)>,
    /// Number of validated remote writer manifests listed under this bound
    /// library during receive (used to detect a vanished previously confirmed
    /// library without confusing a brand-new initial setup).
    pub remote_manifests_seen: usize,
}

#[derive(Debug, Clone)]
struct StoredWriterReceive {
    last_applied_generation: u64,
    last_applied_manifest_key: Option<ObjectKey>,
    last_applied_manifest_digest: Option<Sha256Digest>,
    last_applied_manifest_bytes: Option<Vec<u8>>,
    precarious_book_ids: BTreeSet<String>,
    highest_seen_generation: u64,
    pending_incomplete_generation: Option<u64>,
}

#[derive(Debug, Clone)]
enum PeerWriterDecision {
    /// New complete generation verified (either full or delta-chunk).
    Apply {
        writer_id: WriterId,
        generation: u64,
        manifest_key: ObjectKey,
        manifest_digest: Sha256Digest,
        manifest_bytes: Vec<u8>,
        precarious_book_ids: BTreeSet<String>,
        state: Box<ReplicaState>,
        highest_seen_generation: u64,
        pending_incomplete: Option<(u64, String)>,
        used_delta_fast_path: bool,
    },
    /// Newer generation was incomplete; preserve previously verified state and
    /// record the incomplete marker without failing other writers.
    RecordIncompleteOnly {
        writer_id: WriterId,
        highest_seen_generation: u64,
        pending_incomplete: (u64, String),
    },
}

/// Validate and deduplicate `list_prefix` entries deterministically.
/// Rejects any cross-library object or duplicate key with conflicting metadata.
pub(crate) fn deduplicate_library_listing(
    expected_library: &LibraryId,
    raw: Vec<ObjectSummary>,
) -> ReconcileResult<BTreeMap<ObjectKey, ObjectMeta>> {
    let mut out: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
    for entry in raw {
        if entry.key.library_id() != expected_library {
            return Err(ReconcileError::Format(FormatError::CrossLibraryObject {
                expected: expected_library.as_str().to_string(),
                actual: entry.key.library_id().as_str().to_string(),
                object_key: entry.key.as_str(),
            }));
        }
        if let Some(prev) = out.get(&entry.key) {
            if prev.byte_length != entry.meta.byte_length {
                return Err(ReconcileError::Format(FormatError::ByteLengthMismatch {
                    object_key: entry.key.as_str(),
                    expected: prev.byte_length,
                    actual: entry.meta.byte_length,
                }));
            }
            if prev.digest != entry.meta.digest {
                return Err(ReconcileError::Format(FormatError::DigestMismatch {
                    object_key: entry.key.as_str(),
                    expected: prev.digest.as_prefixed_str(),
                    actual: entry.meta.digest.as_prefixed_str(),
                }));
            }
        } else {
            out.insert(entry.key, entry.meta);
        }
    }
    Ok(out)
}

fn load_stored_writer_receives_on(
    conn: &rusqlite::Connection,
    dest: &DestinationKey,
) -> ReconcileResult<BTreeMap<WriterId, StoredWriterReceive>> {
    let mut stmt = conn.prepare(
        "SELECT writer_id, last_applied_generation, last_applied_manifest_key,
                last_applied_manifest_digest, last_applied_manifest_bytes,
                precarious_book_ids_json, highest_seen_generation,
                pending_incomplete_generation
         FROM sync_writer_receive_state
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
    )?;
    let rows = stmt
        .query_map(
            params![dest.provider, dest.account_id, dest.library_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<Vec<u8>>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = BTreeMap::new();
    for (
        w_raw,
        last_gen_i64,
        key_raw,
        digest_raw,
        manifest_bytes,
        precarious_json,
        highest_i64,
        pending_i64,
    ) in rows
    {
        let writer_id = WriterId::parse(&w_raw)
            .map_err(|e| ReconcileError::CorruptState(format!("receive writer_id: {e}")))?;
        let last_applied_generation = u64::try_from(last_gen_i64)
            .map_err(|_| ReconcileError::CorruptState("negative last_applied_generation".into()))?;
        let last_applied_manifest_key = key_raw.map(|k| ObjectKey::parse(&k)).transpose()?;
        let last_applied_manifest_digest = digest_raw
            .map(|d| Sha256Digest::parse_canonical(&d))
            .transpose()?;
        let precarious_book_ids: BTreeSet<String> = serde_json::from_str(&precarious_json)
            .map_err(|e| ReconcileError::CorruptState(format!("precarious_book_ids_json: {e}")))?;
        let highest_seen_generation = u64::try_from(highest_i64)
            .map_err(|_| ReconcileError::CorruptState("negative highest_seen_generation".into()))?;
        let pending_incomplete_generation = pending_i64
            .map(|g| {
                u64::try_from(g).map_err(|_| {
                    ReconcileError::CorruptState("negative pending_incomplete_generation".into())
                })
            })
            .transpose()?;

        out.insert(
            writer_id,
            StoredWriterReceive {
                last_applied_generation,
                last_applied_manifest_key,
                last_applied_manifest_digest,
                last_applied_manifest_bytes: manifest_bytes,
                precarious_book_ids,
                highest_seen_generation,
                pending_incomplete_generation,
            },
        );
    }
    Ok(out)
}

pub(crate) fn load_writer_receive_states_on(
    conn: &rusqlite::Connection,
    dest: &DestinationKey,
) -> ReconcileResult<Vec<WriterReceiveState>> {
    let mut stmt = conn.prepare(
        "SELECT writer_id, last_applied_generation, last_applied_manifest_key,
                last_applied_manifest_digest, highest_seen_generation,
                pending_incomplete_generation, pending_incomplete_reason, updated_at
         FROM sync_writer_receive_state
         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
         ORDER BY writer_id ASC",
    )?;
    let rows = stmt
        .query_map(
            params![dest.provider, dest.account_id, dest.library_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (
        w_raw,
        last_gen,
        key_raw,
        digest_raw,
        highest_gen,
        pending_gen,
        pending_reason,
        updated_at,
    ) in rows
    {
        let writer_id = WriterId::parse(&w_raw)
            .map_err(|e| ReconcileError::CorruptState(format!("receive writer_id: {e}")))?;
        out.push(WriterReceiveState {
            writer_id,
            last_applied_generation: u64::try_from(last_gen).map_err(|_| {
                ReconcileError::CorruptState("negative last_applied_generation".into())
            })?,
            last_applied_manifest_key: key_raw.map(|k| ObjectKey::parse(&k)).transpose()?,
            last_applied_manifest_digest: digest_raw
                .map(|d| Sha256Digest::parse_canonical(&d))
                .transpose()?,
            highest_seen_generation: u64::try_from(highest_gen).map_err(|_| {
                ReconcileError::CorruptState("negative highest_seen_generation".into())
            })?,
            pending_incomplete_generation: pending_gen
                .map(|g| {
                    u64::try_from(g).map_err(|_| {
                        ReconcileError::CorruptState(
                            "negative pending_incomplete_generation".into(),
                        )
                    })
                })
                .transpose()?,
            pending_incomplete_reason: pending_reason,
            updated_at,
        });
    }
    Ok(out)
}

fn collect_precarious_book_ids(state: &ReplicaState) -> BTreeSet<String> {
    state
        .books
        .iter()
        .filter(|(_, book)| {
            book.lifecycle
                .candidates()
                .iter()
                .any(|c| c.value.is_deleted())
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Attempt the zero-catalog / zero-chat delta-chunk receive fast path when
/// ONLY `reading_state` and/or `annotations` changed relative to `prev_manifest`
/// and no precarious (deleted/deletion-surviving) books exist in `prev`.
#[allow(clippy::too_many_arguments)]
fn try_delta_chunk_reconstruct<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    provider: &P,
    writer_id: WriterId,
    new_manifest: &LibraryManifest,
    prev: &StoredWriterReceive,
) -> ReconcileResult<Option<Result<ReplicaState, String>>> {
    let (Some(prev_key), Some(prev_bytes)) = (
        prev.last_applied_manifest_key.as_ref(),
        prev.last_applied_manifest_bytes.as_deref(),
    ) else {
        return Ok(None);
    };
    if new_manifest.generation <= prev.last_applied_generation {
        return Ok(None);
    }
    let Ok(prev_manifest) = decode_manifest(
        &token.destination.library_id,
        Some(writer_id),
        prev_key,
        prev_bytes,
    ) else {
        return Ok(None);
    };

    if !prev.precarious_book_ids.is_empty() {
        return Ok(None);
    }
    if new_manifest.blobs != prev_manifest.blobs
        || new_manifest.chunks.catalog != prev_manifest.chunks.catalog
        || new_manifest.chunks.chat_histories != prev_manifest.chunks.chat_histories
        || new_manifest.chunks.orphan_chat_messages != prev_manifest.chunks.orphan_chat_messages
    {
        return Ok(None);
    }
    if (prev_manifest.chunks.reading_state.is_some()
        && new_manifest.chunks.reading_state.is_none())
        || (prev_manifest.chunks.annotations.is_some()
            && new_manifest.chunks.annotations.is_none())
    {
        return Ok(None);
    }

    let rs_changed = new_manifest.chunks.reading_state != prev_manifest.chunks.reading_state;
    let ann_changed = new_manifest.chunks.annotations != prev_manifest.chunks.annotations;
    if !rs_changed && !ann_changed {
        return Ok(Some(Ok(ReplicaState::new())));
    }

    let mut delta = ReplicaState::new();

    if rs_changed {
        if let Some(ref rs_ref) = new_manifest.chunks.reading_state {
            let bytes = match provider.get(&rs_ref.object_key) {
                Ok(b) => b,
                Err(ProviderError::NotFound { .. }) => {
                    return Ok(Some(Err(format!(
                        "missing chunk {}",
                        rs_ref.object_key
                    ))));
                }
                Err(ProviderError::Transient { reason, .. }) => {
                    return Ok(Some(Err(format!(
                        "transient chunk error on {}: {reason}",
                        rs_ref.object_key
                    ))));
                }
                Err(other) => return Err(ReconcileError::Provider(other)),
            };
            let chunk = match decode_reading_state_chunk(
                &new_manifest.library_id,
                new_manifest.writer_id,
                rs_ref,
                &bytes,
            ) {
                Ok(c) => c,
                Err(
                    err @ (FormatError::UnsupportedFormatVersion { .. }
                    | FormatError::UnsupportedProtectionMode { .. }
                    | FormatError::ProtectionModeMismatch { .. }),
                ) => {
                    let detail = err.to_string();
                    pause_destination_unsupported(db, token, &detail)?;
                    return Err(ReconcileError::RemoteFormatUnsupported {
                        object_key: rs_ref.object_key.as_str(),
                        detail,
                    });
                }
                Err(other) => return Err(ReconcileError::Format(other)),
            };
            if chunk.protection_mode != new_manifest.protection_mode {
                let err = FormatError::ProtectionModeMismatch {
                    object_key: rs_ref.object_key.as_str(),
                    expected: new_manifest.protection_mode,
                    actual: chunk.protection_mode,
                };
                let detail = err.to_string();
                pause_destination_unsupported(db, token, &detail)?;
                return Err(ReconcileError::RemoteFormatUnsupported {
                    object_key: rs_ref.object_key.as_str(),
                    detail,
                });
            }
            delta.reading_states = chunk.reading_states;
        }
    }

    if ann_changed {
        if let Some(ref ann_ref) = new_manifest.chunks.annotations {
            let bytes = match provider.get(&ann_ref.object_key) {
                Ok(b) => b,
                Err(ProviderError::NotFound { .. }) => {
                    return Ok(Some(Err(format!(
                        "missing chunk {}",
                        ann_ref.object_key
                    ))));
                }
                Err(ProviderError::Transient { reason, .. }) => {
                    return Ok(Some(Err(format!(
                        "transient chunk error on {}: {reason}",
                        ann_ref.object_key
                    ))));
                }
                Err(other) => return Err(ReconcileError::Provider(other)),
            };
            let chunk = match decode_annotations_chunk(
                &new_manifest.library_id,
                new_manifest.writer_id,
                ann_ref,
                &bytes,
            ) {
                Ok(c) => c,
                Err(
                    err @ (FormatError::UnsupportedFormatVersion { .. }
                    | FormatError::UnsupportedProtectionMode { .. }
                    | FormatError::ProtectionModeMismatch { .. }),
                ) => {
                    let detail = err.to_string();
                    pause_destination_unsupported(db, token, &detail)?;
                    return Err(ReconcileError::RemoteFormatUnsupported {
                        object_key: ann_ref.object_key.as_str(),
                        detail,
                    });
                }
                Err(other) => return Err(ReconcileError::Format(other)),
            };
            if chunk.protection_mode != new_manifest.protection_mode {
                let err = FormatError::ProtectionModeMismatch {
                    object_key: ann_ref.object_key.as_str(),
                    expected: new_manifest.protection_mode,
                    actual: chunk.protection_mode,
                };
                let detail = err.to_string();
                pause_destination_unsupported(db, token, &detail)?;
                return Err(ReconcileError::RemoteFormatUnsupported {
                    object_key: ann_ref.object_key.as_str(),
                    detail,
                });
            }
            delta.highlights = chunk.highlights;
            delta.bookmarks = chunk.bookmarks;
            delta.vocab_words = chunk.vocab_words;
        }
    }

    delta.normalize()?;
    Ok(Some(Ok(delta)))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_peer_writer<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    writer_id: WriterId,
    manifests_desc: &[(u64, ObjectKey, ObjectMeta)],
    cached_manifests: &BTreeMap<ObjectKey, Vec<u8>>,
    transient_manifest_errors: &BTreeMap<ObjectKey, String>,
    prev: Option<&StoredWriterReceive>,
) -> ReconcileResult<Option<PeerWriterDecision>> {
    let Some((highest_gen, top_key, top_meta)) = manifests_desc.first() else {
        return Ok(None);
    };
    let listed_highest = *highest_gen;
    let highest_seen_generation = prev
        .map(|p| {
            p.highest_seen_generation
                .max(p.last_applied_generation)
                .max(listed_highest)
        })
        .unwrap_or(listed_highest);

    // If a stale or partial listing omitted a previously observed higher
    // generation that has not yet been applied, keep it marked incomplete so
    // `last_verified_sync_at` cannot advance prematurely.
    let mut newest_incomplete: Option<(u64, String)> = prev.and_then(|p| {
        if p.highest_seen_generation > listed_highest
            && p.highest_seen_generation > p.last_applied_generation
        {
            Some((
                p.highest_seen_generation,
                format!(
                    "previously seen generation {} omitted from current listing",
                    p.highest_seen_generation
                ),
            ))
        } else {
            None
        }
    });

    // Zero-GET idle check when the newest manifest already matches our applied
    // receipt and no incomplete generation is pending.
    if let Some(p) = prev {
        if newest_incomplete.is_none()
            && p.last_applied_generation == highest_seen_generation
            && p.last_applied_manifest_key.as_ref() == Some(top_key)
            && p.last_applied_manifest_digest.as_ref() == Some(&top_meta.digest)
            && p.pending_incomplete_generation.is_none()
        {
            return Ok(None);
        }
    }

    for (generation, manifest_key, listed_meta) in manifests_desc {
        // Strict monotonicity: NEVER re-apply or downgrade to a generation
        // older than our already-applied generation when a stale listing omits
        // a newer already-applied manifest (e.g. G2 omitted while G1 listed)!
        if let Some(p) = prev {
            if *generation < p.last_applied_generation {
                break;
            }
            if *generation == p.last_applied_generation {
                // Verify immutable manifest key & digest identity!
                if p.last_applied_manifest_key.as_ref() != Some(manifest_key)
                    || p.last_applied_manifest_digest.as_ref() != Some(&listed_meta.digest)
                {
                    return Err(ReconcileError::Format(FormatError::DigestMismatch {
                        object_key: manifest_key.as_str(),
                        expected: p
                            .last_applied_manifest_digest
                            .as_ref()
                            .map(Sha256Digest::as_prefixed_str)
                            .unwrap_or_else(|| "<none>".to_string()),
                        actual: listed_meta.digest.as_prefixed_str(),
                    }));
                }
                if let Some(incomplete) = newest_incomplete {
                    return Ok(Some(PeerWriterDecision::RecordIncompleteOnly {
                        writer_id,
                        highest_seen_generation,
                        pending_incomplete: incomplete,
                    }));
                }
                return Ok(None);
            }
        }

        // If preflight isolated a transient read error for this peer manifest,
        // mark this generation incomplete and continue scanning older complete
        // generations without aborting healthy writers.
        if let Some(reason) = transient_manifest_errors.get(manifest_key) {
            newest_incomplete.get_or_insert((
                *generation,
                format!("manifest {manifest_key} unavailable: {reason}"),
            ));
            continue;
        }

        let manifest_bytes = if let Some(cached) = cached_manifests.get(manifest_key) {
            cached.clone()
        } else {
            match provider.get(manifest_key) {
                Ok(bytes) => bytes,
                Err(ProviderError::NotFound { .. }) => {
                    newest_incomplete.get_or_insert((
                        *generation,
                        format!("manifest {manifest_key} not found"),
                    ));
                    continue;
                }
                Err(ProviderError::Transient { reason, .. }) => {
                    newest_incomplete.get_or_insert((
                        *generation,
                        format!("manifest {manifest_key} unavailable: {reason}"),
                    ));
                    continue;
                }
                Err(other) => return Err(ReconcileError::Provider(other)),
            }
        };

        let actual_meta = ObjectMeta::from_bytes(&manifest_bytes);
        if actual_meta.byte_length != listed_meta.byte_length {
            return Err(ReconcileError::Format(FormatError::ByteLengthMismatch {
                object_key: manifest_key.as_str(),
                expected: listed_meta.byte_length,
                actual: actual_meta.byte_length,
            }));
        }
        if actual_meta.digest != listed_meta.digest {
            return Err(ReconcileError::Format(FormatError::DigestMismatch {
                object_key: manifest_key.as_str(),
                expected: listed_meta.digest.as_prefixed_str(),
                actual: actual_meta.digest.as_prefixed_str(),
            }));
        }

        let manifest = match decode_manifest(
            &token.destination.library_id,
            Some(writer_id),
            manifest_key,
            &manifest_bytes,
        ) {
            Ok(m) => m,
            Err(
                err @ (FormatError::UnsupportedFormatVersion { .. }
                | FormatError::UnsupportedProtectionMode { .. }
                | FormatError::ProtectionModeMismatch { .. }),
            ) => {
                let detail = err.to_string();
                pause_destination_unsupported(db, token, &detail)?;
                return Err(ReconcileError::RemoteFormatUnsupported {
                    object_key: manifest_key.as_str(),
                    detail,
                });
            }
            Err(other) => return Err(ReconcileError::Format(other)),
        };
        if let Err(err) =
            validate_protection_mode_for_runtime(manifest.protection_mode, runtime_mode)
        {
            let detail = err.to_string();
            pause_destination_unsupported(db, token, &detail)?;
            return Err(ReconcileError::RemoteFormatUnsupported {
                object_key: manifest_key.as_str(),
                detail,
            });
        }

        // Try delta-chunk fast path first when prior verified manifest matches
        // catalog/chats/blobs unchanged and no precarious books exist.
        if let Some(p) = prev {
            if let Some(delta_res) =
                try_delta_chunk_reconstruct(db, token, provider, writer_id, &manifest, p)?
            {
                match delta_res {
                    Ok(delta_state) => {
                        return Ok(Some(PeerWriterDecision::Apply {
                            writer_id,
                            generation: *generation,
                            manifest_key: manifest_key.clone(),
                            manifest_digest: actual_meta.digest,
                            manifest_bytes,
                            precarious_book_ids: p.precarious_book_ids.clone(),
                            state: Box::new(delta_state),
                            highest_seen_generation,
                            pending_incomplete: newest_incomplete,
                            used_delta_fast_path: true,
                        }));
                    }
                    Err(missing_reason) => {
                        newest_incomplete.get_or_insert((*generation, missing_reason));
                        continue;
                    }
                }
            }
        }

        // Full generation reconstruction over all referenced chunks.
        let mut transient_chunk_err: Option<String> = None;
        let mut fatal_provider_err: Option<ProviderError> = None;
        let full_res = reconstruct_writer_generation(
            &token.destination.library_id,
            Some(writer_id),
            manifest_key,
            &manifest_bytes,
            |chunk_key| match provider.get(chunk_key) {
                Ok(bytes) => Some(bytes),
                Err(ProviderError::NotFound { .. }) => None,
                Err(ProviderError::Transient { reason, .. }) => {
                    transient_chunk_err = Some(format!("transient error on {chunk_key}: {reason}"));
                    None
                }
                Err(other) => {
                    fatal_provider_err = Some(other);
                    None
                }
            },
        );
        if let Some(err) = fatal_provider_err {
            return Err(ReconcileError::Provider(err));
        }
        match full_res {
            Ok(reconstructed) => {
                let precarious_book_ids = collect_precarious_book_ids(&reconstructed.state);
                return Ok(Some(PeerWriterDecision::Apply {
                    writer_id,
                    generation: *generation,
                    manifest_key: manifest_key.clone(),
                    manifest_digest: actual_meta.digest,
                    manifest_bytes,
                    precarious_book_ids,
                    state: Box::new(reconstructed.state),
                    highest_seen_generation,
                    pending_incomplete: newest_incomplete,
                    used_delta_fast_path: false,
                }));
            }
            Err(FormatError::MissingChunk { object_key }) => {
                let reason = transient_chunk_err
                    .take()
                    .unwrap_or_else(|| format!("missing chunk {object_key}"));
                newest_incomplete.get_or_insert((*generation, reason));
                continue;
            }
            Err(
                err @ (FormatError::UnsupportedFormatVersion { .. }
                | FormatError::UnsupportedProtectionMode { .. }
                | FormatError::ProtectionModeMismatch { .. }),
            ) => {
                let detail = err.to_string();
                pause_destination_unsupported(db, token, &detail)?;
                return Err(ReconcileError::RemoteFormatUnsupported {
                    object_key: manifest_key.as_str(),
                    detail,
                });
            }
            Err(fatal) => return Err(ReconcileError::Format(fatal)),
        }
    }

    if let Some(incomplete) = newest_incomplete {
        return Ok(Some(PeerWriterDecision::RecordIncompleteOnly {
            writer_id,
            highest_seen_generation,
            pending_incomplete: incomplete,
        }));
    }
    Ok(None)
}

/// Persist peer receipts and receive state monotonically inside an active
/// `BEGIN IMMEDIATE` transaction:
/// - Rejects any attempt to replace a manifest receipt digest for an immutable
///   `(writer_id, generation)` key (fail closed with `DigestMismatch`).
/// - Never downgrades `last_applied_generation` or overwrites newer applied
///   manifest bytes from a competing pass.
/// - Never clears a `pending_incomplete_generation` strictly newer than the
///   committed `last_applied_generation`.
fn persist_peer_decisions_receipts_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    decisions: &[PeerWriterDecision],
    now: i64,
) -> ReconcileResult<()> {
    for decision in decisions {
        match decision {
            PeerWriterDecision::Apply {
                writer_id,
                generation,
                manifest_key,
                manifest_digest,
                manifest_bytes,
                precarious_book_ids,
                highest_seen_generation,
                pending_incomplete,
                ..
            } => {
                // 1. Enforce immutable receipt digest identity on
                //    `sync_writer_manifest_receipts`.
                let existing_receipt: Option<(String, String)> = tx
                    .query_row(
                        "SELECT manifest_key, manifest_digest
                         FROM sync_writer_manifest_receipts
                         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                           AND writer_id = ?4 AND generation = ?5",
                        params![
                            dest.provider,
                            dest.account_id,
                            dest.library_id.as_str(),
                            writer_id.to_string(),
                            *generation as i64,
                        ],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((ex_key, ex_digest)) = existing_receipt {
                    if ex_key != manifest_key.as_str()
                        || ex_digest != manifest_digest.as_prefixed_str()
                    {
                        return Err(ReconcileError::Format(FormatError::DigestMismatch {
                            object_key: manifest_key.as_str(),
                            expected: ex_digest,
                            actual: manifest_digest.as_prefixed_str(),
                        }));
                    }
                } else {
                    tx.execute(
                        "INSERT INTO sync_writer_manifest_receipts
                           (provider, account_id, library_id, writer_id, generation, manifest_key,
                            manifest_digest, receipt_kind, recorded_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'remote_merged', ?8)",
                        params![
                            dest.provider,
                            dest.account_id,
                            dest.library_id.as_str(),
                            writer_id.to_string(),
                            *generation as i64,
                            manifest_key.as_str(),
                            manifest_digest.as_prefixed_str(),
                            now,
                        ],
                    )?;
                }

                // 2. Enforce strict monotonicity on `sync_writer_receive_state`
                //    and preserve any newer incomplete marker from a competing pass.
                type ExistingReceiveRow = (
                    i64,
                    Option<String>,
                    Option<String>,
                    i64,
                    Option<i64>,
                    Option<String>,
                );
                let existing_state: Option<ExistingReceiveRow> = tx
                    .query_row(
                        "SELECT last_applied_generation, last_applied_manifest_key,
                                last_applied_manifest_digest, highest_seen_generation,
                                pending_incomplete_generation, pending_incomplete_reason
                         FROM sync_writer_receive_state
                         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                           AND writer_id = ?4",
                        params![
                            dest.provider,
                            dest.account_id,
                            dest.library_id.as_str(),
                            writer_id.to_string(),
                        ],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .optional()?;

                let precarious_json = serde_json::to_string(precarious_book_ids).map_err(|e| {
                    ReconcileError::CorruptState(format!("encode precarious: {e}"))
                })?;

                match existing_state {
                    None => {
                        let (pending_gen, pending_reason) = match pending_incomplete {
                            Some((g, r)) if *g > *generation => {
                                (Some(*g as i64), Some(r.as_str()))
                            }
                            _ => (None, None),
                        };
                        tx.execute(
                            "INSERT INTO sync_writer_receive_state
                               (provider, account_id, library_id, writer_id,
                                last_applied_generation, last_applied_manifest_key,
                                last_applied_manifest_digest, last_applied_manifest_bytes,
                                precarious_book_ids_json, highest_seen_generation,
                                pending_incomplete_generation, pending_incomplete_reason,
                                updated_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                            params![
                                dest.provider,
                                dest.account_id,
                                dest.library_id.as_str(),
                                writer_id.to_string(),
                                *generation as i64,
                                manifest_key.as_str(),
                                manifest_digest.as_prefixed_str(),
                                manifest_bytes.as_slice(),
                                precarious_json,
                                (*highest_seen_generation).max(*generation) as i64,
                                pending_gen,
                                pending_reason,
                                now,
                            ],
                        )?;
                    }
                    Some((
                        ex_last_gen_i64,
                        ex_last_key,
                        ex_last_digest,
                        ex_highest_i64,
                        ex_pending_gen_i64,
                        ex_pending_reason,
                    )) => {
                        let ex_last_gen = u64::try_from(ex_last_gen_i64).map_err(|_| {
                            ReconcileError::CorruptState("negative last_applied_generation".into())
                        })?;
                        let ex_highest = u64::try_from(ex_highest_i64).map_err(|_| {
                            ReconcileError::CorruptState("negative highest_seen_generation".into())
                        })?;
                        let ex_pending_gen = ex_pending_gen_i64
                            .map(|g| {
                                u64::try_from(g).map_err(|_| {
                                    ReconcileError::CorruptState(
                                        "negative pending_incomplete_generation".into(),
                                    )
                                })
                            })
                            .transpose()?;

                        if ex_last_gen == *generation
                            && (ex_last_key.as_deref() != Some(manifest_key.as_str().as_str())
                                || ex_last_digest.as_deref()
                                    != Some(manifest_digest.as_prefixed_str().as_str()))
                        {
                            return Err(ReconcileError::Format(FormatError::DigestMismatch {
                                object_key: manifest_key.as_str(),
                                expected: ex_last_digest.unwrap_or_else(|| "<none>".to_string()),
                                actual: manifest_digest.as_prefixed_str(),
                            }));
                        }

                        let effective_applied = ex_last_gen.max(*generation);
                        let next_highest = ex_highest
                            .max(*highest_seen_generation)
                            .max(effective_applied);

                        // Choose the newest incomplete marker strictly above
                        // `effective_applied`, preserving any newer marker set
                        // by a competing pass.
                        let existing_newer_pending = ex_pending_gen
                            .filter(|pg| *pg > effective_applied)
                            .map(|pg| {
                                (
                                    pg,
                                    ex_pending_reason.unwrap_or_else(|| {
                                        "incomplete newer generation pending".to_string()
                                    }),
                                )
                            });
                        let incoming_newer_pending = pending_incomplete
                            .as_ref()
                            .filter(|(pg, _)| *pg > effective_applied)
                            .cloned();
                        let next_pending: Option<(u64, String)> =
                            match (existing_newer_pending, incoming_newer_pending) {
                                (Some(a), Some(b)) => {
                                    if b.0 >= a.0 {
                                        Some(b)
                                    } else {
                                        Some(a)
                                    }
                                }
                                (Some(a), None) => Some(a),
                                (None, Some(b)) => Some(b),
                                (None, None) => None,
                            };

                        if *generation > ex_last_gen {
                            tx.execute(
                                "UPDATE sync_writer_receive_state
                                 SET last_applied_generation = ?1,
                                     last_applied_manifest_key = ?2,
                                     last_applied_manifest_digest = ?3,
                                     last_applied_manifest_bytes = ?4,
                                     precarious_book_ids_json = ?5,
                                     highest_seen_generation = ?6,
                                     pending_incomplete_generation = ?7,
                                     pending_incomplete_reason = ?8,
                                     updated_at = ?9
                                 WHERE provider = ?10 AND account_id = ?11
                                   AND library_id = ?12 AND writer_id = ?13",
                                params![
                                    *generation as i64,
                                    manifest_key.as_str(),
                                    manifest_digest.as_prefixed_str(),
                                    manifest_bytes.as_slice(),
                                    precarious_json,
                                    next_highest as i64,
                                    next_pending.as_ref().map(|(g, _)| *g as i64),
                                    next_pending.as_ref().map(|(_, r)| r.as_str()),
                                    now,
                                    dest.provider,
                                    dest.account_id,
                                    dest.library_id.as_str(),
                                    writer_id.to_string(),
                                ],
                            )?;
                        } else {
                            // Competing pass already applied an equal or newer
                            // generation: preserve `last_applied_*` untouched!
                            tx.execute(
                                "UPDATE sync_writer_receive_state
                                 SET highest_seen_generation = ?1,
                                     pending_incomplete_generation = ?2,
                                     pending_incomplete_reason = ?3,
                                     updated_at = ?4
                                 WHERE provider = ?5 AND account_id = ?6
                                   AND library_id = ?7 AND writer_id = ?8",
                                params![
                                    next_highest as i64,
                                    next_pending.as_ref().map(|(g, _)| *g as i64),
                                    next_pending.as_ref().map(|(_, r)| r.as_str()),
                                    now,
                                    dest.provider,
                                    dest.account_id,
                                    dest.library_id.as_str(),
                                    writer_id.to_string(),
                                ],
                            )?;
                        }
                    }
                }
            }
            PeerWriterDecision::RecordIncompleteOnly {
                writer_id,
                highest_seen_generation,
                pending_incomplete: (pending_gen, pending_reason),
            } => {
                let existing_row: Option<(i64, i64, Option<i64>, Option<String>)> = tx
                    .query_row(
                        "SELECT last_applied_generation, highest_seen_generation,
                                pending_incomplete_generation, pending_incomplete_reason
                         FROM sync_writer_receive_state
                         WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                           AND writer_id = ?4",
                        params![
                            dest.provider,
                            dest.account_id,
                            dest.library_id.as_str(),
                            writer_id.to_string(),
                        ],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;

                match existing_row {
                    None => {
                        tx.execute(
                            "INSERT INTO sync_writer_receive_state
                               (provider, account_id, library_id, writer_id,
                                last_applied_generation, last_applied_manifest_key,
                                last_applied_manifest_digest, last_applied_manifest_bytes,
                                precarious_book_ids_json, highest_seen_generation,
                                pending_incomplete_generation, pending_incomplete_reason,
                                updated_at)
                             VALUES (?1, ?2, ?3, ?4, 0, NULL, NULL, NULL, '[]', ?5, ?6, ?7, ?8)",
                            params![
                                dest.provider,
                                dest.account_id,
                                dest.library_id.as_str(),
                                writer_id.to_string(),
                                (*highest_seen_generation).max(*pending_gen) as i64,
                                *pending_gen as i64,
                                pending_reason,
                                now,
                            ],
                        )?;
                    }
                    Some((ex_last_i64, ex_highest_i64, ex_pending_i64, ex_reason)) => {
                        let ex_last = u64::try_from(ex_last_i64).map_err(|_| {
                            ReconcileError::CorruptState("negative last_applied_generation".into())
                        })?;
                        let ex_highest = u64::try_from(ex_highest_i64).map_err(|_| {
                            ReconcileError::CorruptState("negative highest_seen_generation".into())
                        })?;
                        let ex_pending = ex_pending_i64
                            .map(|g| {
                                u64::try_from(g).map_err(|_| {
                                    ReconcileError::CorruptState(
                                        "negative pending_incomplete_generation".into(),
                                    )
                                })
                            })
                            .transpose()?;

                        let next_highest = ex_highest
                            .max(*highest_seen_generation)
                            .max(*pending_gen)
                            .max(ex_last);

                        // Only keep an incomplete marker strictly above
                        // `ex_last`, preferring the higher generation if a
                        // competing pass saw an even newer incomplete one.
                        let (next_pending_gen, next_pending_reason) =
                            match ex_pending.filter(|ep| *ep > ex_last) {
                                Some(ep) if ep > *pending_gen => (Some(ep), ex_reason),
                                _ if *pending_gen > ex_last => {
                                    (Some(*pending_gen), Some(pending_reason.clone()))
                                }
                                Some(ep) => (Some(ep), ex_reason),
                                None => (None, None),
                            };

                        tx.execute(
                            "UPDATE sync_writer_receive_state
                             SET highest_seen_generation = ?1,
                                 pending_incomplete_generation = ?2,
                                 pending_incomplete_reason = ?3,
                                 updated_at = ?4
                             WHERE provider = ?5 AND account_id = ?6
                               AND library_id = ?7 AND writer_id = ?8",
                            params![
                                next_highest as i64,
                                next_pending_gen.map(|g| g as i64),
                                next_pending_reason.as_deref(),
                                now,
                                dest.provider,
                                dest.account_id,
                                dest.library_id.as_str(),
                                writer_id.to_string(),
                            ],
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Monotonically record a verified direct-fork or prior-writer remote branch in
/// `sync_writer_receive_state` inside the same `BEGIN IMMEDIATE` transaction
/// without modifying local `self_confirmed` rows in
/// `sync_writer_manifest_receipts`.
///
/// This preserves local confirmation provenance on same-number divergent forks
/// while ensuring subsequent passes recognize the rescued remote manifest
/// identity cleanly (and still fail closed if a third divergent digest later
/// replaces it).
fn persist_verified_branch_receive_state_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    branch: &VerifiedRemoteBranch,
    now: i64,
) -> ReconcileResult<()> {
    let precarious_book_ids = collect_precarious_book_ids(&branch.state);
    let precarious_json = serde_json::to_string(&precarious_book_ids)
        .map_err(|e| ReconcileError::CorruptState(format!("encode precarious: {e}")))?;

    type ExistingReceiveRow = (
        i64,
        Option<String>,
        Option<String>,
        i64,
        Option<i64>,
        Option<String>,
    );
    let existing_state: Option<ExistingReceiveRow> = tx
        .query_row(
            "SELECT last_applied_generation, last_applied_manifest_key,
                    last_applied_manifest_digest, highest_seen_generation,
                    pending_incomplete_generation, pending_incomplete_reason
             FROM sync_writer_receive_state
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND writer_id = ?4",
            params![
                dest.provider,
                dest.account_id,
                dest.library_id.as_str(),
                branch.writer_id.to_string(),
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;

    match existing_state {
        None => {
            tx.execute(
                "INSERT INTO sync_writer_receive_state
                   (provider, account_id, library_id, writer_id,
                    last_applied_generation, last_applied_manifest_key,
                    last_applied_manifest_digest, last_applied_manifest_bytes,
                    precarious_book_ids_json, highest_seen_generation,
                    pending_incomplete_generation, pending_incomplete_reason,
                    updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, NULL, ?11)",
                params![
                    dest.provider,
                    dest.account_id,
                    dest.library_id.as_str(),
                    branch.writer_id.to_string(),
                    branch.generation as i64,
                    branch.manifest_key.as_str(),
                    branch.manifest_digest.as_prefixed_str(),
                    branch.manifest_bytes.as_slice(),
                    precarious_json,
                    branch.generation as i64,
                    now,
                ],
            )?;
        }
        Some((
            ex_last_gen_i64,
            ex_last_key,
            ex_last_digest,
            ex_highest_i64,
            ex_pending_gen_i64,
            ex_pending_reason,
        )) => {
            let ex_last_gen = u64::try_from(ex_last_gen_i64).map_err(|_| {
                ReconcileError::CorruptState("negative last_applied_generation".into())
            })?;
            let ex_highest = u64::try_from(ex_highest_i64).map_err(|_| {
                ReconcileError::CorruptState("negative highest_seen_generation".into())
            })?;
            let ex_pending_gen = ex_pending_gen_i64
                .map(|g| {
                    u64::try_from(g).map_err(|_| {
                        ReconcileError::CorruptState(
                            "negative pending_incomplete_generation".into(),
                        )
                    })
                })
                .transpose()?;

            if ex_last_gen == branch.generation
                && (ex_last_key.as_deref() != Some(branch.manifest_key.as_str().as_str())
                    || ex_last_digest.as_deref()
                        != Some(branch.manifest_digest.as_prefixed_str().as_str()))
            {
                return Err(ReconcileError::Format(FormatError::DigestMismatch {
                    object_key: branch.manifest_key.as_str(),
                    expected: ex_last_digest.unwrap_or_else(|| "<none>".to_string()),
                    actual: branch.manifest_digest.as_prefixed_str(),
                }));
            }

            let effective_applied = ex_last_gen.max(branch.generation);
            let next_highest = ex_highest.max(effective_applied);
            let next_pending = ex_pending_gen
                .filter(|pg| *pg > effective_applied)
                .map(|pg| {
                    (
                        pg,
                        ex_pending_reason
                            .unwrap_or_else(|| "incomplete newer generation pending".to_string()),
                    )
                });

            if branch.generation > ex_last_gen {
                tx.execute(
                    "UPDATE sync_writer_receive_state
                     SET last_applied_generation = ?1,
                         last_applied_manifest_key = ?2,
                         last_applied_manifest_digest = ?3,
                         last_applied_manifest_bytes = ?4,
                         precarious_book_ids_json = ?5,
                         highest_seen_generation = ?6,
                         pending_incomplete_generation = ?7,
                         pending_incomplete_reason = ?8,
                         updated_at = ?9
                     WHERE provider = ?10 AND account_id = ?11
                       AND library_id = ?12 AND writer_id = ?13",
                    params![
                        branch.generation as i64,
                        branch.manifest_key.as_str(),
                        branch.manifest_digest.as_prefixed_str(),
                        branch.manifest_bytes.as_slice(),
                        precarious_json,
                        next_highest as i64,
                        next_pending.as_ref().map(|(g, _)| *g as i64),
                        next_pending.as_ref().map(|(_, r)| r.as_str()),
                        now,
                        dest.provider,
                        dest.account_id,
                        dest.library_id.as_str(),
                        branch.writer_id.to_string(),
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE sync_writer_receive_state
                     SET highest_seen_generation = ?1,
                         pending_incomplete_generation = ?2,
                         pending_incomplete_reason = ?3,
                         updated_at = ?4
                     WHERE provider = ?5 AND account_id = ?6
                       AND library_id = ?7 AND writer_id = ?8",
                    params![
                        next_highest as i64,
                        next_pending.as_ref().map(|(g, _)| *g as i64),
                        next_pending.as_ref().map(|(_, r)| r.as_str()),
                        now,
                        dest.provider,
                        dest.account_id,
                        dest.library_id.as_str(),
                        branch.writer_id.to_string(),
                    ],
                )?;
            }
        }
    }
    Ok(())
}

/// Merge local asset inspection results gathered independently across
/// unmerged branches (used on fork-rotation paths where local + peer states
/// cannot be merged in memory before rotation).
fn extend_local_assets_inspection(
    dst: &mut LocalAssetInspection,
    other: LocalAssetInspection,
) {
    dst.valid_assets.extend(other.valid_assets);
    for spec in other.missing_assets {
        if !dst
            .missing_assets
            .iter()
            .any(|m| m.book_id == spec.book_id && m.asset_kind == spec.asset_kind)
        {
            dst.missing_assets.push(spec);
        }
    }
    dst.books_without_cover.extend(other.books_without_cover);
}

/// Adjust out-of-lock `local_assets` for any racing local book import that
/// landed between our read snapshot and `BEGIN IMMEDIATE` commit.
fn adjust_assets_for_racing_local_imports(
    projection: &crate::sync::merge::ReplicaProjection,
    local_assets: &LocalAssetInspection,
) -> LocalAssetInspection {
    let mut adjusted = local_assets.clone();
    for book_id in projection.books.keys() {
        let already_classified_file = adjusted
            .valid_assets
            .contains(&(book_id.clone(), AssetKind::BookFile))
            || adjusted
                .missing_assets
                .iter()
                .any(|m| m.book_id == *book_id && m.asset_kind == AssetKind::BookFile);
        if !already_classified_file {
            adjusted
                .valid_assets
                .insert((book_id.clone(), AssetKind::BookFile));
        }
        let already_classified_cover = adjusted
            .valid_assets
            .contains(&(book_id.clone(), AssetKind::Cover))
            || adjusted.books_without_cover.contains(book_id)
            || adjusted
                .missing_assets
                .iter()
                .any(|m| m.book_id == *book_id && m.asset_kind == AssetKind::Cover);
        if !already_classified_cover {
            adjusted
                .valid_assets
                .insert((book_id.clone(), AssetKind::Cover));
        }
    }
    adjusted
}

/// Receive all compatible complete remote metadata updates for `token`, verify
/// compatibility and direct/relayed writer forks across EVERY individual
/// branch (including prior writers), and atomically commit rotation (if
/// needed) + history merges + visible SQLite projection + receipts + download
/// queue in ONE `BEGIN IMMEDIATE` transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) fn receive_remote_updates<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &P,
    observed_account_id: Option<&str>,
    now: i64,
    abort_flag: Option<&AtomicBool>,
    mut hook: Option<&mut InstallBoundaryHook<'_>>,
) -> ReconcileResult<ReceiveOutcome> {
    check_not_aborted(abort_flag)?;
    if let Some(observed) = observed_account_id {
        if observed != token.destination.account_id {
            return Err(ReconcileError::Publish(
                DurablePublishError::AccountMismatch {
                    expected: token.destination.account_id.clone(),
                    observed: Some(observed.to_string()),
                },
            ));
        }
    }

    for attempt in 0..MAX_RECEIVE_CONCURRENCY_RETRIES {
        // 1. Read-only compatibility, direct-fork, and prior-writer planning:
        //    NEVER commits remote branch merges or rotations before projection!
        //    Isolates transient errors on unrelated peer manifests so healthy
        //    peers still receive while unsafe local publication stays blocked.
        let mut planned = plan_remote_compatibility_and_forks(
            db,
            token,
            runtime_mode,
            provider,
            true,
            abort_flag,
        )?;

        // 2. Credit our own already-confirmed active staged generation BEFORE
        //    inspecting remote peers for relayed forks.
        let has_active_staged = {
            let conn = db.reader();
            ensure_reconcile_schema_ready_on(&conn)?;
            load_staged_generation_summary_on(&conn, &token.destination)?.is_some()
        };
        if has_active_staged {
            if let ConfirmOutcome::GenerationConflict { .. } =
                observe_and_confirm_staged_with_abort(
                    db,
                    token,
                    runtime_mode,
                    provider,
                    observed_account_id,
                    abort_flag,
                )?
            {
                planned = plan_remote_compatibility_and_forks(
                    db,
                    token,
                    runtime_mode,
                    provider,
                    true,
                    abort_flag,
                )?;
            }
        }
        let current_writer = planned.active_writer;
        let remote_manifests_seen = planned
            .dedup_listed
            .keys()
            .filter(|k| matches!(k, ObjectKey::Manifest { .. }))
            .count();
        let prior_writer_ids: BTreeSet<WriterId> = planned
            .prior_writer_branches
            .iter()
            .map(|b| b.writer_id)
            .collect();

        // 3. Group unrelated peer manifests from the validated library listing.
        let mut peer_manifests: BTreeMap<WriterId, Vec<(u64, ObjectKey, ObjectMeta)>> =
            BTreeMap::new();
        for (key, meta) in &planned.dedup_listed {
            if let ObjectKey::Manifest {
                writer_id,
                generation,
                ..
            } = key
            {
                if *writer_id != current_writer && !prior_writer_ids.contains(writer_id) {
                    peer_manifests
                        .entry(*writer_id)
                        .or_default()
                        .push((*generation, key.clone(), meta.clone()));
                }
            }
        }
        for list in peer_manifests.values_mut() {
            list.sort_by_key(|(gen, _, _)| std::cmp::Reverse(*gen));
        }

        // 4. Snapshot receive receipts and local state via read_conn (no write lock).
        let (
            stored_receives,
            local_state_before,
            dirty_before,
            rev_seq_before,
            last_synced_before,
            has_staged_before,
        ) = {
            let mut conn = db.reader();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            ensure_reconcile_schema_ready_on(&tx)?;
            let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
            let local_meta = load_local_state_opt_on(&tx)?
                .ok_or_else(|| ReconcileError::CorruptState("sync_local_state missing".into()))?;
            if local_meta.writer_id != current_writer {
                tx.commit()?;
                if attempt + 1 < MAX_RECEIVE_CONCURRENCY_RETRIES {
                    continue;
                }
                return Err(ReconcileError::Publish(
                    DurablePublishError::ConcurrentStateChange {
                        detail: "writer rotated concurrently during receive".to_string(),
                    },
                ));
            }
            let stored = load_stored_writer_receives_on(&tx, &token.destination)?;
            let replica = load_replica_state_on(&tx)?;
            let dirty = list_dirty_revisions_on(&tx)?;
            let last_synced_raw: Option<String> = tx
                .query_row(
                    "SELECT last_synced_state_digest FROM sync_destinations
                     WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                    params![
                        token.destination.provider,
                        token.destination.account_id,
                        token.destination.library_id.as_str(),
                    ],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let last_synced = last_synced_raw
                .map(|raw| Sha256Digest::parse_canonical(&raw))
                .transpose()?;
            let has_staged = load_staged_generation_summary_on(&tx, &token.destination)?.is_some();
            tx.commit()?;
            (
                stored,
                replica,
                dirty,
                local_meta.revision_seq,
                last_synced,
                has_staged,
            )
        };

        // 5. Evaluate every peer writer independently (preserving prior verified
        //    state on incomplete/transient generations and continuing healthy writers).
        let mut decisions = Vec::new();
        for (peer_writer, manifests_desc) in &peer_manifests {
            if let Some(decision) = evaluate_peer_writer(
                db,
                token,
                runtime_mode,
                provider,
                *peer_writer,
                manifests_desc,
                &planned.fetched_manifest_bytes,
                &planned.transient_peer_manifests,
                stored_receives.get(peer_writer),
            )? {
                decisions.push(decision);
            }
        }

        let mut applied_writers = Vec::new();
        let mut incomplete_writers = Vec::new();
        let mut used_delta_chunk_fast_path = false;

        for decision in &decisions {
            match decision {
                PeerWriterDecision::Apply {
                    writer_id,
                    generation,
                    pending_incomplete,
                    used_delta_fast_path,
                    ..
                } => {
                    applied_writers.push((*writer_id, *generation));
                    if let Some((inc_gen, ref reason)) = pending_incomplete {
                        incomplete_writers.push((*writer_id, *inc_gen, reason.clone()));
                    }
                    if *used_delta_fast_path {
                        used_delta_chunk_fast_path = true;
                    }
                }
                PeerWriterDecision::RecordIncompleteOnly {
                    writer_id,
                    pending_incomplete: (inc_gen, reason),
                    ..
                } => {
                    incomplete_writers.push((*writer_id, *inc_gen, reason.clone()));
                }
            }
        }
        // Carry forward previously incomplete writers still unresolved.
        for (w, st) in &stored_receives {
            if let Some(inc_gen) = st.pending_incomplete_generation {
                if !decisions.iter().any(|d| match d {
                    PeerWriterDecision::Apply { writer_id, .. }
                    | PeerWriterDecision::RecordIncompleteOnly { writer_id, .. } => writer_id == w,
                }) && !incomplete_writers.iter().any(|(iw, _, _)| iw == w)
                {
                    incomplete_writers.push((
                        *w,
                        inc_gen,
                        "pending incomplete generation still unresolved".to_string(),
                    ));
                }
            }
        }

        let transient_peer_manifest_errors: Vec<(ObjectKey, String)> = planned
            .transient_peer_manifests
            .iter()
            .map(|(k, r)| (k.clone(), r.clone()))
            .collect();

        let has_planned_remote_work = planned.direct_fork.is_some()
            || !planned.prior_writer_branches.is_empty()
            || !decisions.is_empty();

        if !has_planned_remote_work {
            return Ok(ReceiveOutcome {
                remote_check: RemoteCheckOutcome {
                    active_writer: current_writer,
                    rotated_from: None,
                    fork_reason: None,
                    merged_remote_generations: Vec::new(),
                    abandoned_stale_staged_generation: planned.abandoned_stale_staged_generation,
                },
                applied_writers,
                incomplete_writers,
                relayed_fork_rotated_from: None,
                affected: AffectedIds::default(),
                queued_downloads: 0,
                used_delta_chunk_fast_path: false,
                transient_peer_manifest_errors,
                remote_manifests_seen,
            });
        }

        // 6. Check EVERY INDIVIDUAL verified branch (direct-fork, prior-writer,
        //    and every peer writer) for a writer fork BEFORE combining or
        //    merging any remote states!
        let direct_fork_reason = planned.direct_fork.as_ref().map(|df| df.reason.clone());
        let relayed_fork_reason = if direct_fork_reason.is_none() {
            let prior_relayed = planned.prior_writer_branches.iter().find_map(|b| {
                detect_relayed_writer_fork(
                    current_writer,
                    &local_state_before,
                    &dirty_before,
                    &b.state,
                )
            });
            prior_relayed.or_else(|| {
                decisions.iter().find_map(|d| match d {
                    PeerWriterDecision::Apply { state, .. } => detect_relayed_writer_fork(
                        current_writer,
                        &local_state_before,
                        &dirty_before,
                        state,
                    ),
                    PeerWriterDecision::RecordIncompleteOnly { .. } => None,
                })
            })
        } else {
            None
        };

        let needs_rotation = direct_fork_reason.is_some() || relayed_fork_reason.is_some();

        // Optional deterministic hook invoked AFTER our read snapshot and
        // remote verification, immediately BEFORE `BEGIN IMMEDIATE` commit
        // (for testing real independent MCP metadata-read races!).
        if attempt == 0 {
            if let Some(cb) = hook.as_deref_mut() {
                if let Err(reason) = cb(InstallBoundary::DuringMetadataReadBeforeCommit, None) {
                    return Err(ReconcileError::InterruptedAtBoundary {
                        boundary: InstallBoundary::DuringMetadataReadBeforeCommit,
                        book_id: None,
                        asset_kind: None,
                        reason,
                    });
                }
            }
        }

        if needs_rotation {
            // Fail closed if our exact active staged manifest is still in
            // flight remotely or an unsuperseded abandoned manifest is live.
            if let Some(active_staged) = {
                let conn = db.reader();
                load_staged_generation_summary_on(&conn, &token.destination)?
            } {
                if active_staged.writer_id == current_writer
                    && active_staged.status != "conflicted"
                    && is_exact_staged_manifest_in_flight(provider, &active_staged)?
                {
                    return Err(ReconcileError::Publish(
                        DurablePublishError::PriorStagePendingResolution {
                            writer_id: active_staged.writer_id,
                            generation: active_staged.generation,
                            object_key: active_staged.manifest_key.as_str(),
                        },
                    ));
                }
            }
            let (max_confirmed, abandoned) = {
                let conn = db.reader();
                load_writer_confirmed_ceiling_and_abandoned_on(
                    &conn,
                    &token.destination,
                    current_writer,
                )?
            };
            ensure_no_live_unsuperseded_abandoned_manifest(
                provider,
                &token.destination.library_id,
                current_writer,
                max_confirmed,
                &abandoned,
            )?;

            // Inspect local assets OUTSIDE the write lock independently per
            // branch WITHOUT merging unrotated local state against conflicting
            // remote states.
            let mut local_assets = inspect_local_assets(
                db,
                &token.destination.library_id,
                &local_state_before.project(),
            )?;
            if let Some(ref df) = planned.direct_fork {
                for branch in &df.branches {
                    let b_assets = inspect_local_assets(
                        db,
                        &token.destination.library_id,
                        &branch.state.project(),
                    )?;
                    extend_local_assets_inspection(&mut local_assets, b_assets);
                }
            }
            for branch in &planned.prior_writer_branches {
                let b_assets = inspect_local_assets(
                    db,
                    &token.destination.library_id,
                    &branch.state.project(),
                )?;
                extend_local_assets_inspection(&mut local_assets, b_assets);
            }
            for decision in &decisions {
                if let PeerWriterDecision::Apply { state, .. } = decision {
                    let p_assets = inspect_local_assets(
                        db,
                        &token.destination.library_id,
                        &state.project(),
                    )?;
                    extend_local_assets_inspection(&mut local_assets, p_assets);
                }
            }

            let mut direct_branches: Vec<VerifiedRemoteBranch> = planned
                .direct_fork
                .as_ref()
                .map(|df| df.branches.clone())
                .unwrap_or_default();
            direct_branches.sort_by_key(|b| b.generation);
            let mut merged_remote_generations: Vec<(WriterId, u64)> = direct_branches
                .iter()
                .chain(planned.prior_writer_branches.iter())
                .map(|b| (b.writer_id, b.generation))
                .collect();

            // Atomically rotate writer FIRST, then abandon stage + merge EVERY
            // branch + record verified branch receive state + project visible
            // tables + persist receipts + sync download queue inside ONE
            // `BEGIN IMMEDIATE` transaction!
            let (rotated_state, (apply_res, queued_downloads, retired_pins, retired_downloads)) =
                rotate_writer_identity_with(
                    db,
                    Some(current_writer),
                    |tx, _rotated, _prev, tx_now| {
                        ensure_reconcile_schema_ready_on(tx)
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        check_not_aborted(abort_flag)
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        verify_active_binding_on(tx, token, runtime_mode)
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        if let Some(existing_staged) =
                            load_staged_generation_summary_on(tx, &token.destination)
                                .map_err(|e| AppError::Other(e.to_string()))?
                        {
                            record_abandoned_receipt_in_tx(
                                tx,
                                &token.destination,
                                existing_staged.writer_id,
                                existing_staged.generation,
                                &existing_staged.manifest_key,
                                &existing_staged.manifest_digest,
                                tx_now,
                            )
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        }
                        let retired = delete_staged_rows_in_tx(tx, &token.destination)
                            .map_err(|e| AppError::Other(e.to_string()))?;

                        let before_snapshot = load_replica_state_on(tx)?;
                        for branch in &direct_branches {
                            merge_remote_branch_in_tx(tx, &token.destination, branch, tx_now)
                                .map_err(|e| AppError::Other(e.to_string()))?;
                            persist_verified_branch_receive_state_in_tx(
                                tx,
                                &token.destination,
                                branch,
                                tx_now,
                            )
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        }
                        for branch in &planned.prior_writer_branches {
                            merge_remote_branch_in_tx(tx, &token.destination, branch, tx_now)
                                .map_err(|e| AppError::Other(e.to_string()))?;
                            persist_verified_branch_receive_state_in_tx(
                                tx,
                                &token.destination,
                                branch,
                                tx_now,
                            )
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        }

                        let mut current_local = load_replica_state_on(tx)?;
                        let mut merged_any_peer = false;
                        for decision in &decisions {
                            if let PeerWriterDecision::Apply { state, .. } = decision {
                                current_local
                                    .merge_into(state)
                                    .map_err(|e| AppError::Other(e.to_string()))?;
                                merged_any_peer = true;
                            }
                        }
                        if merged_any_peer {
                            current_local
                                .normalize()
                                .map_err(|e| AppError::Other(e.to_string()))?;
                            validate_merged_state_wire_invariants(&current_local)
                                .map_err(|e| AppError::Other(e.to_string()))?;
                            persist_replica_state_on(tx, &current_local, tx_now)?;
                        }

                        let projection = current_local.project();
                        let mut apply_res =
                            apply_projection_in_tx(tx, &current_local, &projection, tx_now)
                                .map_err(|e| AppError::Other(e.to_string()))?;
                        collect_causal_diff_affected(
                            &before_snapshot,
                            &current_local,
                            &mut apply_res.affected,
                        );
                        persist_peer_decisions_receipts_in_tx(
                            tx,
                            &token.destination,
                            &decisions,
                            tx_now,
                        )
                        .map_err(|e| AppError::Other(e.to_string()))?;
                        let adjusted_assets =
                            adjust_assets_for_racing_local_imports(&projection, &local_assets);
                        let (queued, retired_dl) = sync_download_queue_in_tx(
                            tx,
                            &token.destination,
                            &projection,
                            &adjusted_assets,
                            false,
                            tx_now,
                        )
                        .map_err(|e| AppError::Other(e.to_string()))?;
                        tx.execute(
                            "UPDATE sync_destinations
                             SET last_synced_state_digest = NULL, updated_at = ?1
                             WHERE provider = ?2 AND account_id = ?3 AND library_id = ?4",
                            params![
                                tx_now,
                                token.destination.provider,
                                token.destination.account_id,
                                token.destination.library_id.as_str(),
                            ],
                        )?;
                        check_not_aborted(abort_flag)
                            .map_err(|e| AppError::Other(e.to_string()))?;
                        Ok((apply_res, queued, retired, retired_dl))
                    },
                )?;

            remove_owned_pinned_files(&db.data_dir, &retired_pins);
            remove_owned_staged_downloads(&db.data_dir, &retired_downloads);
            unlink_deleted_book_files_after_commit(db, &apply_res.deleted_book_files);
            let combined_reason = direct_fork_reason
                .clone()
                .or_else(|| relayed_fork_reason.clone());
            log::info!(
                "sync::reconcile: rotated {current_writer} -> {} on writer fork ({:?})",
                rotated_state.writer_id,
                combined_reason
            );
            merged_remote_generations.sort_by_key(|(w, g)| (*w, *g));
            merged_remote_generations.dedup();

            return Ok(ReceiveOutcome {
                remote_check: RemoteCheckOutcome {
                    active_writer: rotated_state.writer_id,
                    rotated_from: Some(current_writer),
                    fork_reason: combined_reason,
                    merged_remote_generations,
                    abandoned_stale_staged_generation: planned.abandoned_stale_staged_generation,
                },
                applied_writers,
                incomplete_writers,
                relayed_fork_rotated_from: relayed_fork_reason.map(|_| current_writer),
                affected: apply_res.affected,
                queued_downloads,
                used_delta_chunk_fast_path,
                transient_peer_manifest_errors,
                remote_manifests_seen,
            });
        }

        // 7. No writer rotation needed: preview merged state, verify local
        //    assets, and compute loop-prevention fingerprint OUTSIDE SQLite's
        //    write lock!
        let mut preview_merged = local_state_before.clone();
        let has_state_merges =
            !planned.prior_writer_branches.is_empty() || !applied_writers.is_empty();
        if has_state_merges {
            for branch in &planned.prior_writer_branches {
                preview_merged.merge_into(&branch.state)?;
            }
            for decision in &decisions {
                if let PeerWriterDecision::Apply { state, .. } = decision {
                    preview_merged.merge_into(state)?;
                }
            }
            preview_merged.normalize()?;
            validate_merged_state_wire_invariants(&preview_merged)?;
        }
        let preview_proj = preview_merged.project();
        let local_assets =
            inspect_local_assets(db, &token.destination.library_id, &preview_proj)?;

        let synced_fp_after: Option<Sha256Digest> =
            if has_state_merges && dirty_before.is_empty() && !has_staged_before {
                let was_synced_before = replica_state_is_empty(&local_state_before)
                    || last_synced_before.as_ref()
                        == Some(&compute_state_fingerprint(&local_state_before)?);
                if was_synced_before {
                    Some(compute_state_fingerprint(&preview_merged)?)
                } else {
                    None
                }
            } else {
                None
            };

        // 8. Commit prior-writer merges + peer merges + visible projection +
        //    receipts + download queue atomically inside ONE `BEGIN IMMEDIATE`
        //    transaction!
        let tx_outcome = commit_receive_in_tx(
            db,
            token,
            runtime_mode,
            current_writer,
            rev_seq_before,
            &local_state_before,
            &planned.prior_writer_branches,
            &decisions,
            &local_assets,
            synced_fp_after.as_ref(),
            now,
            abort_flag,
        );

        match tx_outcome {
            Ok((apply_res, queued_downloads, retired_downloads)) => {
                remove_owned_staged_downloads(&db.data_dir, &retired_downloads);
                unlink_deleted_book_files_after_commit(db, &apply_res.deleted_book_files);
                let merged_remote_generations: Vec<(WriterId, u64)> = planned
                    .prior_writer_branches
                    .iter()
                    .map(|b| (b.writer_id, b.generation))
                    .collect();
                return Ok(ReceiveOutcome {
                    remote_check: RemoteCheckOutcome {
                        active_writer: current_writer,
                        rotated_from: None,
                        fork_reason: None,
                        merged_remote_generations,
                        abandoned_stale_staged_generation: planned
                            .abandoned_stale_staged_generation,
                    },
                    applied_writers,
                    incomplete_writers,
                    relayed_fork_rotated_from: None,
                    affected: apply_res.affected,
                    queued_downloads,
                    used_delta_chunk_fast_path,
                    transient_peer_manifest_errors,
                    remote_manifests_seen,
                });
            }
            Err(ReconcileError::Publish(DurablePublishError::ConcurrentStateChange { .. }))
                if attempt + 1 < MAX_RECEIVE_CONCURRENCY_RETRIES =>
            {
                continue;
            }
            Err(other) => return Err(other),
        }
    }

    Err(ReconcileError::Publish(
        DurablePublishError::ConcurrentStateChange {
            detail: "receive contended with concurrent writer state changes".to_string(),
        },
    ))
}

#[allow(clippy::too_many_arguments)]
fn commit_receive_in_tx(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    expected_writer: WriterId,
    expected_rev_seq: u64,
    local_state_before: &ReplicaState,
    prior_writer_branches: &[VerifiedRemoteBranch],
    decisions: &[PeerWriterDecision],
    local_assets: &LocalAssetInspection,
    synced_fp_after: Option<&Sha256Digest>,
    now: i64,
    abort_flag: Option<&AtomicBool>,
) -> ReconcileResult<(super::project::ProjectionApplyResult, usize, Vec<String>)> {
    let mut conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    check_not_aborted(abort_flag)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;

    let current_local_meta = load_local_state_opt_on(&tx)?
        .ok_or_else(|| ReconcileError::CorruptState("sync_local_state missing".into()))?;
    if current_local_meta.writer_id != expected_writer {
        return Err(ReconcileError::Publish(
            DurablePublishError::ConcurrentStateChange {
                detail: "writer rotated concurrently before receive commit".to_string(),
            },
        ));
    }

    let current_local_initial = load_replica_state_on(&tx)?;
    let local_unchanged_since_snapshot = current_local_initial == *local_state_before;
    let current_dirty = list_dirty_revisions_on(&tx)?;

    // Re-check EVERY individual branch for relayed writer forks against live
    // `current_local_initial` and `current_dirty` BEFORE merging!
    for branch in prior_writer_branches {
        if let Some(reason) = detect_relayed_writer_fork(
            expected_writer,
            &current_local_initial,
            &current_dirty,
            &branch.state,
        ) {
            return Err(ReconcileError::Publish(
                DurablePublishError::ConcurrentStateChange {
                    detail: format!(
                        "relayed fork emerged concurrently in prior-writer branch: {reason}"
                    ),
                },
            ));
        }
    }
    for decision in decisions {
        if let PeerWriterDecision::Apply { state, .. } = decision {
            if let Some(reason) = detect_relayed_writer_fork(
                expected_writer,
                &current_local_initial,
                &current_dirty,
                state,
            ) {
                return Err(ReconcileError::Publish(
                    DurablePublishError::ConcurrentStateChange {
                        detail: format!("relayed fork emerged concurrently before commit: {reason}"),
                    },
                ));
            }
        }
    }

    // Merge prior-writer branches first (preserving their verified remote
    // blobs, receipts, and receive identity inside this same transaction).
    let before_snapshot = current_local_initial.clone();
    for branch in prior_writer_branches {
        merge_remote_branch_in_tx(&tx, &token.destination, branch, now)?;
        persist_verified_branch_receive_state_in_tx(&tx, &token.destination, branch, now)?;
    }

    let mut current_local = if prior_writer_branches.is_empty() {
        current_local_initial
    } else {
        load_replica_state_on(&tx)?
    };
    let mut merged_any_peer = false;
    for decision in decisions {
        if let PeerWriterDecision::Apply { state, .. } = decision {
            current_local.merge_into(state)?;
            merged_any_peer = true;
        }
    }
    if merged_any_peer {
        current_local.normalize()?;
        validate_merged_state_wire_invariants(&current_local)?;
        persist_replica_state_on(&tx, &current_local, now)?;
    }

    let projection = current_local.project();
    let mut apply_res = apply_projection_in_tx(&tx, &current_local, &projection, now)?;
    collect_causal_diff_affected(&before_snapshot, &current_local, &mut apply_res.affected);
    persist_peer_decisions_receipts_in_tx(&tx, &token.destination, decisions, now)?;

    let adjusted_assets = adjust_assets_for_racing_local_imports(&projection, local_assets);
    let (queued, retired_downloads) = sync_download_queue_in_tx(
        &tx,
        &token.destination,
        &projection,
        &adjusted_assets,
        false,
        now,
    )?;

    // Advance `last_synced_state_digest` ONLY when no local dirty edits or
    // staged work exist, `revision_seq` did not advance, and `sync_*` history
    // remained identical to our pre-merge snapshot.
    if let Some(fp_after) = synced_fp_after {
        if local_unchanged_since_snapshot
            && current_dirty.is_empty()
            && current_local_meta.revision_seq == expected_rev_seq
            && load_staged_generation_summary_on(&tx, &token.destination)?.is_none()
        {
            tx.execute(
                "UPDATE sync_destinations
                 SET last_synced_state_digest = ?1, updated_at = ?2
                 WHERE provider = ?3 AND account_id = ?4 AND library_id = ?5",
                params![
                    fp_after.as_prefixed_str(),
                    now,
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                ],
            )?;
        }
    }

    check_not_aborted(abort_flag)?;
    tx.commit()?;
    Ok((apply_res, queued, retired_downloads))
}

/// Record entity IDs whose causal sync record changed during merge even when
/// the projected scalar winner in visible SQLite tables stayed identical (e.g.
/// an alternate reading position, competing note text, or deletion-survival
/// conflict arrived or resolved).
fn collect_causal_diff_affected(
    before: &ReplicaState,
    after: &ReplicaState,
    affected: &mut AffectedIds,
) {
    for id in before.books.keys().chain(after.books.keys()) {
        if before.books.get(id) != after.books.get(id) {
            affected.book_ids.insert(id.clone());
        }
    }
    for book_id in before
        .reading_states
        .keys()
        .chain(after.reading_states.keys())
    {
        if before.reading_states.get(book_id) != after.reading_states.get(book_id) {
            affected.book_ids.insert(book_id.clone());
        }
    }
    for id in before.highlights.keys().chain(after.highlights.keys()) {
        if before.highlights.get(id) != after.highlights.get(id) {
            affected.highlight_ids.insert(id.clone());
            if let Some(hl) = after.highlights.get(id).or_else(|| before.highlights.get(id)) {
                affected.book_ids.insert(hl.book_id.clone());
            }
        }
    }
    for id in before.bookmarks.keys().chain(after.bookmarks.keys()) {
        if before.bookmarks.get(id) != after.bookmarks.get(id) {
            affected.bookmark_ids.insert(id.clone());
            if let Some(bm) = after.bookmarks.get(id).or_else(|| before.bookmarks.get(id)) {
                affected.book_ids.insert(bm.book_id.clone());
            }
        }
    }
    for id in before.vocab_words.keys().chain(after.vocab_words.keys()) {
        if before.vocab_words.get(id) != after.vocab_words.get(id) {
            affected.vocab_ids.insert(id.clone());
            if let Some(vw) = after
                .vocab_words
                .get(id)
                .or_else(|| before.vocab_words.get(id))
            {
                affected.book_ids.insert(vw.book_id.clone());
            }
        }
    }
    for id in before.collections.keys().chain(after.collections.keys()) {
        if before.collections.get(id) != after.collections.get(id) {
            affected.collection_ids.insert(id.clone());
        }
    }
    for cid in before
        .collection_memberships
        .keys()
        .chain(after.collection_memberships.keys())
    {
        let before_map = before.collection_memberships.get(cid);
        let after_map = after.collection_memberships.get(cid);
        if before_map != after_map {
            affected.collection_ids.insert(cid.clone());
            let empty = BTreeMap::new();
            let bm = before_map.unwrap_or(&empty);
            let am = after_map.unwrap_or(&empty);
            for bid in bm.keys().chain(am.keys()) {
                if bm.get(bid) != am.get(bid) {
                    affected.book_ids.insert(bid.clone());
                }
            }
        }
    }
    for id in before.chats.keys().chain(after.chats.keys()) {
        if before.chats.get(id) != after.chats.get(id) {
            affected.chat_ids.insert(id.clone());
            if let Some(chat) = after.chats.get(id).or_else(|| before.chats.get(id)) {
                affected.book_ids.insert(chat.book_id.clone());
            }
        }
    }
    for id in before
        .chat_messages
        .keys()
        .chain(after.chat_messages.keys())
    {
        if before.chat_messages.get(id) != after.chat_messages.get(id) {
            if let Some(msg) = after
                .chat_messages
                .get(id)
                .or_else(|| before.chat_messages.get(id))
            {
                affected.chat_ids.insert(msg.chat_id.clone());
                if let Some(chat) = after
                    .chats
                    .get(&msg.chat_id)
                    .or_else(|| before.chats.get(&msg.chat_id))
                {
                    affected.book_ids.insert(chat.book_id.clone());
                }
            }
        }
    }
}

/// Also record verified remote blob metadata in `sync_known_remote_blobs` inside
/// a short write tx (used after downloading & verifying a blob independently).
pub(crate) fn record_verified_downloaded_blob_in_tx(
    tx: &Transaction<'_>,
    dest: &DestinationKey,
    digest: &Sha256Digest,
    byte_length: u64,
    object_key: &ObjectKey,
    now: i64,
) -> ReconcileResult<()> {
    record_remote_blobs_in_tx(
        tx,
        dest,
        &[(digest.clone(), byte_length, object_key.clone())],
        now,
    )?;
    Ok(())
}
