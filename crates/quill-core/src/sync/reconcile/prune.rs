//! Safe local-writer manifest and unreachable metadata chunk pruning (#370 M3c).
//!
//! Retention invariants:
//! - Runs ONLY after a new confirmed generation of our current local writer
//!   (tracked per writer via `(last_pruned_writer_id, last_pruned_generation)` so
//!   writer rotation never suppresses the new writer's cleanup).
//! - Retains the local writer's latest THREE confirmed generations plus every
//!   manifest and chunk referenced by any active staged or live abandoned work.
//! - NEVER treats a partial listing as proof of unreachability: verifies every
//!   omitted known manifest via `confirmation_status`/`head`, skips under any
//!   omitted live manifest or ambiguous status, and restricts chunk deletion
//!   strictly to chunks explicitly referenced by obsolete manifests that were
//!   decoded, verified, AND successfully deleted in this pass (never sweeping
//!   unexplained chunks from a listing).
//! - Revalidates active binding, local writer identity, staged work, and
//!   receipts immediately before performing destructive deletes (without holding
//!   a SQLite write lock across provider I/O).
//! - NEVER touches other writers (including prior rotated writers), shared
//!   blobs (`blobs/`), or deletion markers inside retained history.
//! - Deletes older manifests FIRST and verified obsolete chunks SECOND; fails
//!   closed on any manifest delete error or ambiguous status and skips advancing
//!   the prune watermark.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, OptionalExtension, TransactionBehavior};

use crate::db::Db;
use crate::error::AppError;
use crate::sync::format::{decode_manifest, ObjectKey, Sha256Digest};
use crate::sync::identity::load_local_state_opt_on;
use crate::sync::merge::WriterId;
use crate::sync::publish::{
    ensure_no_live_unsuperseded_abandoned_manifest, load_staged_generation_summary_on,
    verify_active_binding_on, BindingToken, ConfirmationStatus, ObjectMeta, PublicationRuntimeMode,
    StagedGenerationSummary, SyncObjectProvider,
};

use super::receive::deduplicate_library_listing;
use super::{ensure_reconcile_schema_ready_on, ReconcileError, ReconcileResult};

/// Number of most recent confirmed generations retained per local writer.
pub const RETAINED_CONFIRMED_GENERATIONS: usize = 3;

/// Deterministic result of a local-writer safe pruning attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneOutcome {
    /// No newly confirmed generation above this writer's prune watermark, or
    /// confirmed count is still `<= RETAINED_CONFIRMED_GENERATIONS`.
    NotNeeded,
    /// Cleanup skipped safely because remote or local state was uncertain.
    SkippedUnsafe { reason: String },
    /// Older local-writer manifests and verified obsolete chunks were pruned safely.
    Pruned {
        writer_id: WriterId,
        retained_generations: Vec<u64>,
        deleted_manifests: Vec<ObjectKey>,
        deleted_chunks: Vec<ObjectKey>,
    },
}

struct PruneSnapshot {
    local_writer: WriterId,
    last_confirmed_generation: u64,
    last_pruned_generation: u64,
    self_confirmed: BTreeMap<u64, (ObjectKey, Sha256Digest)>,
    abandoned: BTreeMap<u64, Sha256Digest>,
    staged_summary: Option<StagedGenerationSummary>,
    staged_manifest_bytes: Option<Vec<u8>>,
}

fn take_prune_snapshot(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
) -> ReconcileResult<PruneSnapshot> {
    let mut conn = db.reader();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    ensure_reconcile_schema_ready_on(&tx)?;
    let _ = verify_active_binding_on(&tx, token, runtime_mode)?;
    let local_writer = load_local_state_opt_on(&tx)?
        .ok_or_else(|| ReconcileError::CorruptState("sync_local_state missing".into()))?
        .writer_id;

    let last_confirmed_i64: i64 = tx
        .query_row(
            "SELECT last_confirmed_generation FROM sync_destination_writers
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3 AND writer_id = ?4",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
                local_writer.to_string(),
            ],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let last_confirmed_generation = u64::try_from(last_confirmed_i64)
        .map_err(|_| ReconcileError::CorruptState("negative last_confirmed_generation".into()))?;

    let prune_row: Option<(Option<String>, i64)> = tx
        .query_row(
            "SELECT last_pruned_writer_id, last_pruned_generation FROM sync_reconcile_state
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let last_pruned_generation = match prune_row {
        Some((Some(w_raw), gen_i64)) => {
            let pruned_writer = WriterId::parse(&w_raw)
                .map_err(|e| ReconcileError::CorruptState(format!("last_pruned_writer_id: {e}")))?;
            if pruned_writer == local_writer {
                u64::try_from(gen_i64).map_err(|_| {
                    ReconcileError::CorruptState("negative last_pruned_generation".into())
                })?
            } else {
                0
            }
        }
        _ => 0,
    };

    let mut self_confirmed = BTreeMap::new();
    let mut abandoned = BTreeMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT generation, manifest_key, manifest_digest, receipt_kind
             FROM sync_writer_manifest_receipts
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND writer_id = ?4 AND receipt_kind IN ('self_confirmed', 'abandoned')",
        )?;
        let rows = stmt
            .query_map(
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    local_writer.to_string(),
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for (g_i64, k_raw, d_raw, kind) in rows {
            let g = u64::try_from(g_i64)
                .map_err(|_| ReconcileError::CorruptState("negative receipt gen".into()))?;
            let k = ObjectKey::parse(&k_raw)?;
            let d = Sha256Digest::parse_canonical(&d_raw)?;
            if kind == "self_confirmed" {
                self_confirmed.insert(g, (k, d));
            } else {
                abandoned.insert(g, d);
            }
        }
    }

    let staged_summary = load_staged_generation_summary_on(&tx, &token.destination)?;
    let staged_manifest_bytes: Option<Vec<u8>> = if staged_summary.is_some() {
        tx.query_row(
            "SELECT manifest_bytes FROM sync_staged_generations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![
                token.destination.provider,
                token.destination.account_id,
                token.destination.library_id.as_str(),
            ],
            |r| r.get(0),
        )
        .optional()?
    } else {
        None
    };

    tx.commit()?;
    Ok(PruneSnapshot {
        local_writer,
        last_confirmed_generation,
        last_pruned_generation,
        self_confirmed,
        abandoned,
        staged_summary,
        staged_manifest_bytes,
    })
}

/// Revalidate binding, local writer, staged generation, and receipt ceiling
/// immediately before executing destructive remote deletes (outside any write
/// lock). Returns `Err` on stale binding / account switch and `Ok(Some(reason))`
/// when local state changed concurrently and pruning must be skipped safely.
fn revalidate_before_delete(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    snap: &PruneSnapshot,
) -> ReconcileResult<Option<String>> {
    let cur = take_prune_snapshot(db, token, runtime_mode)?;
    if cur.local_writer != snap.local_writer {
        return Ok(Some(format!(
            "local writer rotated from {} to {} during prune scan",
            snap.local_writer, cur.local_writer
        )));
    }
    if cur.staged_summary != snap.staged_summary {
        return Ok(Some(
            "staged generation changed during prune scan".to_string(),
        ));
    }
    if cur.last_confirmed_generation != snap.last_confirmed_generation
        || cur.self_confirmed != snap.self_confirmed
        || cur.abandoned != snap.abandoned
    {
        return Ok(Some(
            "writer confirmation or abandoned receipts changed during prune scan".to_string(),
        ));
    }
    Ok(None)
}

/// Probe an omitted manifest key via `confirmation_status` and `head` to verify
/// whether it is truly absent or hidden by a partial/stale listing.
fn ensure_omitted_manifest_truly_absent<P: SyncObjectProvider>(
    provider: &P,
    key: &ObjectKey,
) -> Result<(), String> {
    match provider.confirmation_status(key) {
        Ok(ConfirmationStatus::Missing) => {}
        Ok(ConfirmationStatus::Confirmed { .. }) => {
            return Err(format!(
                "partial listing omitted confirmed manifest {key}; skipping pruning"
            ));
        }
        Ok(ConfirmationStatus::Staged { .. }) => {
            return Err(format!(
                "partial listing omitted staged manifest {key}; skipping pruning"
            ));
        }
        Ok(ConfirmationStatus::Failed { reason, .. }) => {
            return Err(format!(
                "omitted manifest {key} has ambiguous failed status ({reason}); skipping pruning"
            ));
        }
        Err(err) => {
            return Err(format!(
                "ambiguous confirmation_status for omitted manifest {key}: {err}; skipping pruning"
            ));
        }
    }
    match provider.head(key) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(format!(
            "partial listing omitted manifest {key} still present via head; skipping pruning"
        )),
        Err(err) => Err(format!(
            "ambiguous head for omitted manifest {key}: {err}; skipping pruning"
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PruneExecution {
    pub outcome: PruneOutcome,
    pub detected_sibling: bool,
    pub detected_missing_library: bool,
}

/// Safely prune ONLY the current local writer's older confirmed manifests and
/// verified obsolete metadata chunks after new confirmation, retaining its
/// latest three confirmed generations plus any staged work.
pub fn prune_local_writer_history<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    now: i64,
) -> ReconcileResult<PruneOutcome> {
    prune_local_writer_history_with_hook(db, token, runtime_mode, provider, now, None)
}

/// Testable entry point invoking an optional deterministic hook right after the
/// remote scan completes and immediately before pre-delete revalidation and
/// remote deletions (for racing account switches, writer rotations, and new
/// staged publications).
pub(crate) fn prune_local_writer_history_with_hook<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    now: i64,
    before_delete_hook: Option<&mut dyn FnMut()>,
) -> ReconcileResult<PruneOutcome> {
    Ok(prune_local_writer_history_detailed(
        db,
        token,
        runtime_mode,
        provider,
        now,
        before_delete_hook,
    )?
    .outcome)
}

pub(super) fn prune_local_writer_history_detailed<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    now: i64,
    before_delete_hook: Option<&mut dyn FnMut()>,
) -> ReconcileResult<PruneExecution> {
    let mut detected_sibling = false;
    let mut detected_missing_library = false;
    let outcome = prune_local_writer_history_inner(
        db,
        token,
        runtime_mode,
        provider,
        now,
        before_delete_hook,
        &mut detected_sibling,
        &mut detected_missing_library,
    )?;
    Ok(PruneExecution {
        outcome,
        detected_sibling,
        detected_missing_library,
    })
}

#[allow(clippy::too_many_arguments)]
fn prune_local_writer_history_inner<P: SyncObjectProvider>(
    db: &Db,
    token: &BindingToken,
    runtime_mode: PublicationRuntimeMode,
    provider: &mut P,
    now: i64,
    before_delete_hook: Option<&mut dyn FnMut()>,
    detected_sibling: &mut bool,
    detected_missing_library: &mut bool,
) -> ReconcileResult<PruneOutcome> {
    let snap = take_prune_snapshot(db, token, runtime_mode)?;
    let lib_prefix = ObjectKey::library_prefix(&token.destination.library_id);

    // Only prune after a new confirmation for THIS writer when more than 3
    // confirmed generations exist.
    if snap.last_confirmed_generation == 0
        || snap.last_confirmed_generation <= snap.last_pruned_generation
        || snap.self_confirmed.len() <= RETAINED_CONFIRMED_GENERATIONS
    {
        return Ok(PruneOutcome::NotNeeded);
    }

    // Uncertainty guard 1: no conflicted or foreign-writer active stage.
    let mut retained_manifest_keys: BTreeSet<ObjectKey> = BTreeSet::new();
    let mut retained_chunk_keys: BTreeSet<ObjectKey> = BTreeSet::new();
    let mut accounted_staged_manifests: BTreeMap<ObjectKey, ObjectMeta> = BTreeMap::new();
    if let Some(ref staged) = snap.staged_summary {
        if staged.writer_id != snap.local_writer {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!(
                    "unresolved prior-writer stage ({}, gen {}) pending reconciliation",
                    staged.writer_id, staged.generation
                ),
            });
        }
        if staged.status == "conflicted" {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!(
                    "staged generation {} is conflicted; skipping pruning",
                    staged.generation
                ),
            });
        }
        let Some(ref bytes) = snap.staged_manifest_bytes else {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: "staged manifest bytes missing; skipping pruning".to_string(),
            });
        };
        let Ok(staged_manifest) = decode_manifest(
            &token.destination.library_id,
            Some(snap.local_writer),
            &staged.manifest_key,
            bytes,
        ) else {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: "staged manifest failed verification; skipping pruning".to_string(),
            });
        };
        accounted_staged_manifests.insert(
            staged.manifest_key.clone(),
            ObjectMeta::from_bytes(bytes),
        );
        retained_manifest_keys.insert(staged.manifest_key.clone());
        for (_, _, cref) in staged_manifest.chunks.all_refs() {
            retained_chunk_keys.insert(cref.object_key.clone());
        }
    }

    // Uncertainty guard 2: no live unsuperseded abandoned manifest above last_confirmed.
    if ensure_no_live_unsuperseded_abandoned_manifest(
        provider,
        &token.destination.library_id,
        snap.local_writer,
        snap.last_confirmed_generation,
        &snap.abandoned,
    )
    .is_err()
    {
        return Ok(PruneOutcome::SkippedUnsafe {
            reason: "unsuperseded abandoned manifest is still live remotely".to_string(),
        });
    }

    // List ONLY our own local writer's prefix (`writers/<local_writer>/`).
    let writer_prefix = format!(
        "v2/libraries/{}/writers/{}/",
        token.destination.library_id.as_str(),
        snap.local_writer
    );
    let listed = match provider.list_prefix(&writer_prefix) {
        Ok(raw) => match deduplicate_library_listing(&token.destination.library_id, raw) {
            Ok(d) => d,
            Err(err) => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("listing verification failed: {err}"),
                });
            }
        },
        Err(err) => {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("provider list_prefix failed: {err}"),
            });
        }
    };

    let mut visible_manifests: BTreeMap<u64, (ObjectKey, ObjectMeta)> = BTreeMap::new();
    for (key, meta) in listed {
        match key {
            ObjectKey::Manifest {
                ref library_id,
                writer_id,
                generation,
            } => {
                if *library_id != token.destination.library_id || writer_id != snap.local_writer {
                    return Ok(PruneOutcome::SkippedUnsafe {
                        reason: format!("unexpected manifest key under writer prefix: {key}"),
                    });
                }
                // Uncertainty guard 3: every visible manifest MUST match our
                // known self-confirmed, abandoned, or active staged receipts.
                let recognized = snap
                    .self_confirmed
                    .get(&generation)
                    .is_some_and(|(k, d)| *k == key && *d == meta.digest)
                    || snap
                        .abandoned
                        .get(&generation)
                        .is_some_and(|d| *d == meta.digest)
                    || snap.staged_summary.as_ref().is_some_and(|s| {
                        s.writer_id == snap.local_writer
                            && s.generation == generation
                            && s.manifest_key == key
                            && s.manifest_digest == meta.digest
                    });
                if !recognized {
                    return Ok(PruneOutcome::SkippedUnsafe {
                        reason: format!(
                            "unexplained remote manifest {key} for local writer; skipping pruning"
                        ),
                    });
                }
                visible_manifests.insert(generation, (key, meta));
            }
            ObjectKey::Chunk {
                ref library_id,
                writer_id,
                ..
            } => {
                if *library_id != token.destination.library_id || writer_id != snap.local_writer {
                    return Ok(PruneOutcome::SkippedUnsafe {
                        reason: format!("unexpected chunk key under writer prefix: {key}"),
                    });
                }
            }
            ObjectKey::Blob { .. } => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("unexpected blob key under writer prefix: {key}"),
                });
            }
            ObjectKey::MigrationBaseline { .. } => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("unexpected migration baseline key under writer prefix: {key}"),
                });
            }
        }
    }

    let visible_confirmed_manifests: BTreeMap<ObjectKey, ObjectMeta> = visible_manifests
        .values()
        .map(|(k, m)| (k.clone(), m.clone()))
        .collect();

    // Uncertainty guard 3b: require the provider to prove complete coverage of
    // all live confirmed and staged manifests under `writer_prefix` so an
    // omitted or hidden same-writer clone manifest (reusing chunks from G1!)
    // can never lose its referenced chunks.
    match provider.verify_complete_writer_manifest_coverage(
        &writer_prefix,
        &visible_confirmed_manifests,
        &accounted_staged_manifests,
    ) {
        Ok(true) => {}
        Ok(false) => {
            if let Some(reason) = provider.unresolved_discovery_reason(&lib_prefix) {
                if reason.contains("ambiguous_sibling_libraries") {
                    *detected_sibling = true;
                } else if reason.contains("remote_library_missing") {
                    *detected_missing_library = true;
                }
            }
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: "provider cannot verify complete writer manifest coverage (hidden, omitted, or unaccounted staged manifest present); skipping pruning".to_string(),
            });
        }
        Err(err) => {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("writer manifest coverage verification failed: {err}"),
            });
        }
    }

    // Select the latest 3 confirmed generations to retain.
    let mut confirmed_gens_desc: Vec<u64> = snap.self_confirmed.keys().copied().collect();
    confirmed_gens_desc.sort_by_key(|g| std::cmp::Reverse(*g));
    let retained_generations: Vec<u64> = confirmed_gens_desc
        .iter()
        .take(RETAINED_CONFIRMED_GENERATIONS)
        .copied()
        .collect();
    let Some(&min_retained_gen) = retained_generations.last() else {
        return Ok(PruneOutcome::NotNeeded);
    };

    // Uncertainty guard 4: EVERY retained confirmed manifest MUST be visible,
    // match its receipt digest, decode cleanly, AND have all referenced chunks
    // remotely confirmed!
    for &gen in &retained_generations {
        let (expected_key, expected_digest) = &snap.self_confirmed[&gen];
        let Some((vis_key, vis_meta)) = visible_manifests.get(&gen) else {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("retained confirmed manifest gen {gen} is missing from listing"),
            });
        };
        if vis_key != expected_key || vis_meta.digest != *expected_digest {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("retained confirmed manifest gen {gen} metadata mismatch"),
            });
        }
        let bytes = match provider.get(expected_key) {
            Ok(b) => b,
            Err(err) => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("failed to read retained manifest {expected_key}: {err}"),
                });
            }
        };
        let actual_meta = ObjectMeta::from_bytes(&bytes);
        if actual_meta != *vis_meta {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("retained manifest {expected_key} digest/length changed"),
            });
        }
        let manifest = match decode_manifest(
            &token.destination.library_id,
            Some(snap.local_writer),
            expected_key,
            &bytes,
        ) {
            Ok(m) => m,
            Err(err) => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("retained manifest {expected_key} failed decode: {err}"),
                });
            }
        };
        retained_manifest_keys.insert(expected_key.clone());
        for (_, _, cref) in manifest.chunks.all_refs() {
            let expected_chunk_meta = ObjectMeta {
                byte_length: cref.byte_length,
                digest: cref.digest.clone(),
            };
            let confirmed_ok = match provider.head(&cref.object_key) {
                Ok(Some(m)) if m == expected_chunk_meta => true,
                _ => matches!(
                    provider.confirmation_status(&cref.object_key),
                    Ok(ConfirmationStatus::Confirmed { meta }) if meta == expected_chunk_meta
                ),
            };
            if !confirmed_ok {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!(
                        "retained chunk {} for gen {gen} is not remotely confirmed",
                        cref.object_key
                    ),
                });
            }
            retained_chunk_keys.insert(cref.object_key.clone());
        }
    }

    // Uncertainty guard 5: protect chunks of EVERY visible abandoned manifest
    // and verify any omitted abandoned manifest is truly absent (not hidden by
    // a partial listing).
    for (&ab_gen, ab_digest) in &snap.abandoned {
        if let Some((ab_key, ab_meta)) = visible_manifests.get(&ab_gen) {
            if ab_meta.digest != *ab_digest {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("abandoned manifest {ab_key} digest mismatch"),
                });
            }
            let Ok(bytes) = provider.get(ab_key) else {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("visible abandoned manifest {ab_key} unreadable"),
                });
            };
            let actual_meta = ObjectMeta::from_bytes(&bytes);
            if actual_meta != *ab_meta {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("abandoned manifest {ab_key} metadata changed"),
                });
            }
            let Ok(m) = decode_manifest(
                &token.destination.library_id,
                Some(snap.local_writer),
                ab_key,
                &bytes,
            ) else {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("visible abandoned manifest {ab_key} failed decode"),
                });
            };
            retained_manifest_keys.insert(ab_key.clone());
            for (_, _, cref) in m.chunks.all_refs() {
                retained_chunk_keys.insert(cref.object_key.clone());
            }
        } else {
            let ab_key = ObjectKey::manifest(
                token.destination.library_id.clone(),
                snap.local_writer,
                ab_gen,
            )?;
            if let Err(reason) = ensure_omitted_manifest_truly_absent(provider, &ab_key) {
                return Ok(PruneOutcome::SkippedUnsafe { reason });
            }
        }
    }

    // Uncertainty guard 6: inspect EVERY older self-confirmed manifest
    // (`g < min_retained_gen`).
    // - If omitted from listing, verify via `confirmation_status` & `head` that
    //   it is genuinely gone; if it still exists (partial listing!) or status is
    //   ambiguous, skip pruning completely so we never leave a dangling manifest!
    // - If visible, read and decode it FIRST so chunk deletion is strictly
    //   limited to chunks explicitly referenced by verified obsolete manifests
    //   deleted in this pass (never sweeping arbitrary listed chunks that might
    //   belong to a hidden cloned writer's newer generation!).
    struct PlannedObsoleteManifest {
        generation: u64,
        manifest_key: ObjectKey,
        referenced_chunks: Vec<ObjectKey>,
    }

    let mut manifests_to_delete: Vec<PlannedObsoleteManifest> = Vec::new();
    for (&old_gen, (expected_key, expected_digest)) in &snap.self_confirmed {
        if old_gen >= min_retained_gen || retained_manifest_keys.contains(expected_key) {
            continue;
        }
        let Some((vis_key, vis_meta)) = visible_manifests.get(&old_gen) else {
            if let Err(reason) = ensure_omitted_manifest_truly_absent(provider, expected_key) {
                return Ok(PruneOutcome::SkippedUnsafe { reason });
            }
            continue;
        };
        if vis_key != expected_key || vis_meta.digest != *expected_digest {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("obsolete manifest gen {old_gen} metadata mismatch"),
            });
        }
        let bytes = match provider.get(expected_key) {
            Ok(b) => b,
            Err(err) => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("failed to read obsolete manifest {expected_key}: {err}"),
                });
            }
        };
        let actual_meta = ObjectMeta::from_bytes(&bytes);
        if actual_meta != *vis_meta {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("obsolete manifest {expected_key} metadata changed"),
            });
        }
        let manifest = match decode_manifest(
            &token.destination.library_id,
            Some(snap.local_writer),
            expected_key,
            &bytes,
        ) {
            Ok(m) => m,
            Err(err) => {
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!("obsolete manifest {expected_key} failed decode: {err}"),
                });
            }
        };
        let referenced_chunks: Vec<ObjectKey> = manifest
            .chunks
            .all_refs()
            .into_iter()
            .map(|(_, _, cref)| cref.object_key.clone())
            .collect();
        manifests_to_delete.push(PlannedObsoleteManifest {
            generation: old_gen,
            manifest_key: expected_key.clone(),
            referenced_chunks,
        });
    }
    manifests_to_delete.sort_by_key(|m| m.generation);

    // Optional deterministic hook right after scan and before pre-delete
    // revalidation / destructive deletes.
    if let Some(hook) = before_delete_hook {
        hook();
    }

    // Revalidate active binding, writer identity, staged work, receipts,
    // sibling absence, and complete provider manifest coverage immediately
    // BEFORE any destructive provider delete (without holding a SQLite write
    // lock across provider calls).
    if let Some(reason) = revalidate_before_delete(db, token, runtime_mode, &snap)? {
        return Ok(PruneOutcome::SkippedUnsafe { reason });
    }
    match provider.discover_sibling_libraries() {
        Ok(mut sibs) => {
            sibs.retain(|id| *id != token.destination.library_id);
            if !sibs.is_empty() {
                *detected_sibling = true;
                return Ok(PruneOutcome::SkippedUnsafe {
                    reason: format!(
                        "ambiguous_sibling_libraries: {} unexpected sibling library(ies) detected before pruning",
                        sibs.len()
                    ),
                });
            }
        }
        Err(err) => {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("pre-delete sibling discovery check failed: {err}"),
            });
        }
    }
    match provider.verify_complete_writer_manifest_coverage(
        &writer_prefix,
        &visible_confirmed_manifests,
        &accounted_staged_manifests,
    ) {
        Ok(true) => {}
        Ok(false) => {
            if let Some(reason) = provider.unresolved_discovery_reason(&lib_prefix) {
                if reason.contains("ambiguous_sibling_libraries") {
                    *detected_sibling = true;
                    return Ok(PruneOutcome::SkippedUnsafe {
                        reason: "ambiguous_sibling_libraries: unexpected sibling library detected before pruning".to_string(),
                    });
                } else if reason.contains("remote_library_missing") {
                    *detected_missing_library = true;
                    return Ok(PruneOutcome::SkippedUnsafe {
                        reason: "remote_library_missing: bound library missing before pruning".to_string(),
                    });
                }
            }
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: "writer manifest coverage changed before deletes; skipping pruning"
                    .to_string(),
            });
        }
        Err(err) => {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: format!("pre-delete writer manifest coverage check failed: {err}"),
            });
        }
    }

    // Step 1: Delete older manifests FIRST; fail closed on any delete error or
    // unexpected false return by protecting remaining manifests' chunks and
    // aborting chunk deletion so we never leave a dangling manifest.
    let mut deleted_manifests = Vec::new();
    let mut obsolete_chunk_candidates: BTreeSet<ObjectKey> = BTreeSet::new();
    let mut had_delete_error = false;
    let mut abort_chunk_pruning = false;

    for item in &manifests_to_delete {
        debug_assert!(matches!(
            item.manifest_key,
            ObjectKey::Manifest { ref library_id, writer_id, .. }
            if *library_id == token.destination.library_id && writer_id == snap.local_writer
        ));
        if abort_chunk_pruning {
            for ck in &item.referenced_chunks {
                retained_chunk_keys.insert(ck.clone());
            }
            continue;
        }
        match provider.delete(&item.manifest_key) {
            Ok(true) => {
                deleted_manifests.push(item.manifest_key.clone());
                for ck in &item.referenced_chunks {
                    obsolete_chunk_candidates.insert(ck.clone());
                }
            }
            Ok(false) => {
                had_delete_error = true;
                abort_chunk_pruning = true;
                for ck in &item.referenced_chunks {
                    retained_chunk_keys.insert(ck.clone());
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                if err_s.contains("ambiguous_sibling_libraries") {
                    *detected_sibling = true;
                } else if err_s.contains("remote_library_missing") {
                    *detected_missing_library = true;
                }
                had_delete_error = true;
                abort_chunk_pruning = true;
                for ck in &item.referenced_chunks {
                    retained_chunk_keys.insert(ck.clone());
                }
            }
        }
    }

    // Step 2: Revalidate once more before deleting ONLY verified obsolete
    // metadata chunks belonging exclusively to `local_writer` that are NOT
    // referenced by any retained, staged, abandoned, or failed-delete manifest.
    let mut deleted_chunks = Vec::new();
    if !abort_chunk_pruning && !obsolete_chunk_candidates.is_empty() {
        if let Some(_reason) = revalidate_before_delete(db, token, runtime_mode, &snap)? {
            had_delete_error = true;
        } else {
            for chunk_key in obsolete_chunk_candidates {
                if retained_chunk_keys.contains(&chunk_key) {
                    continue;
                }
                if !matches!(
                    &chunk_key,
                    ObjectKey::Chunk { library_id, writer_id, .. }
                    if *library_id == token.destination.library_id && *writer_id == snap.local_writer
                ) {
                    continue;
                }
                // Fail closed on any non-Confirmed or ambiguous chunk status.
                match provider.confirmation_status(&chunk_key) {
                    Ok(ConfirmationStatus::Confirmed { .. }) => {}
                    Ok(ConfirmationStatus::Missing) => continue,
                    Ok(ConfirmationStatus::Staged { .. })
                    | Ok(ConfirmationStatus::Failed { .. })
                    | Err(_) => {
                        had_delete_error = true;
                        continue;
                    }
                }
                match provider.delete(&chunk_key) {
                    Ok(true) => deleted_chunks.push(chunk_key),
                    Ok(false) => {}
                    Err(err) => {
                        let err_s = err.to_string();
                        if err_s.contains("ambiguous_sibling_libraries") {
                            *detected_sibling = true;
                            had_delete_error = true;
                            break;
                        } else if err_s.contains("remote_library_missing") {
                            *detected_missing_library = true;
                            had_delete_error = true;
                            break;
                        }
                        had_delete_error = true;
                    }
                }
            }
        }
    }

    // Advance per-writer `(last_pruned_writer_id, last_pruned_generation)` ONLY
    // when pruning completed cleanly and binding + writer still match.
    if !had_delete_error {
        let mut conn = db
            .conn
            .lock()
            .map_err(|e| AppError::Other(format!("db conn mutex: {e}")))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_reconcile_schema_ready_on(&tx)?;
        let binding_ok = verify_active_binding_on(&tx, token, runtime_mode).is_ok();
        let writer_unchanged = load_local_state_opt_on(&tx)?
            .is_some_and(|st| st.writer_id == snap.local_writer);
        if binding_ok && writer_unchanged {
            tx.execute(
                "INSERT INTO sync_reconcile_state
                   (provider, account_id, library_id, last_pruned_writer_id,
                    last_pruned_generation, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(provider, account_id, library_id) DO UPDATE SET
                   last_pruned_generation = CASE
                     WHEN last_pruned_writer_id = excluded.last_pruned_writer_id
                       THEN MAX(last_pruned_generation, excluded.last_pruned_generation)
                     ELSE excluded.last_pruned_generation
                   END,
                   last_pruned_writer_id = excluded.last_pruned_writer_id,
                   updated_at = excluded.updated_at",
                params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                    snap.local_writer.to_string(),
                    snap.last_confirmed_generation as i64,
                    now,
                ],
            )?;
            tx.commit()?;
        }
    }

    if deleted_manifests.is_empty() && deleted_chunks.is_empty() {
        if *detected_sibling {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: "ambiguous_sibling_libraries: unexpected sibling library detected during pruning".to_string(),
            });
        }
        if *detected_missing_library {
            return Ok(PruneOutcome::SkippedUnsafe {
                reason: "remote_library_missing: bound library disappeared during pruning"
                    .to_string(),
            });
        }
        if !had_delete_error {
            return Ok(PruneOutcome::NotNeeded);
        }
    }

    Ok(PruneOutcome::Pruned {
        writer_id: snap.local_writer,
        retained_generations,
        deleted_manifests,
        deleted_chunks,
    })
}
