//! Strictly read-only recovery & join preview planner (#370 M5a).
//!
//! Contacts the injected legacy source and/or v2 `SyncObjectProvider` ONLY via
//! shared immutable references (`&dyn LegacySource`, `&P`), guaranteeing zero
//! writes to originals, active SQLite, capture state, destination binding, or
//! remote objects during preview.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::Db;
use crate::sync::format::{
    decode_manifest, validate_entity_id, validate_merged_state_wire_invariants, LibraryId,
    ObjectKey, ProtectionMode, Sha256Digest,
};
use crate::sync::identity::CaptureState;
use crate::sync::merge::{
    AuthoringPair, BookFormat, BookRecord, BookmarkRecord, ChatMessageRecord, ChatRecord,
    CollectionMembershipRecord, CollectionRecord, ContentRef, FieldCandidate, FieldRegister,
    HighlightRecord, LifecycleState, MembershipState, MergeError, ReadingPosition,
    ReadingStateRecord, ReplicaProjection, ReplicaState, ReviewCounter, SyncDomain, VersionVector,
    VocabMastery, VocabSchedule, VocabWordRecord, WriterId,
};
use crate::sync::publish::{
    compute_state_fingerprint, reconstruct_library_view_with_mode,
    validate_protection_mode_for_runtime, DestinationKey, ProviderError, PublicationRuntimeMode,
    ReconstructError, SyncObjectProvider,
};
use crate::sync::reconcile::{
    allocate_distinct_book_rel_path, canonical_rel_path_key, is_safe_book_rel_path,
};

use super::baseline::{
    build_migration_baseline, canonical_reading_position_value, canonical_vocab_schedule_value,
    detect_subsequent_legacy_writes, discover_and_verify_remote_baselines,
    EncodedMigrationBaseline, MigrationBaseline, RemoteBaselineDiscovery, SubsequentLegacyWrite,
};
use super::inventory::{
    inventory_legacy_source, inventory_local_library, LegacySourceInventory, LocalInventory,
    LocalPendingEvent, MaterializedBook, MaterializedChat, MaterializedCollection,
    MaterializedHighlight, MaterializedVocab, VerifiedAssetState, PRE_SYNC_DEVICE_SENTINEL,
};
use super::legacy_source::{LegacyEventBody, LegacySource};
use super::{RecoveryDiagnostic, RecoveryError, RecoveryResult, UnresolvedItem};

/// Explicit recovery/join flow chosen by the reader/caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryScenario {
    /// Connect local library to an empty v2 sync destination (no legacy source).
    EmptyDestination,
    /// Join an existing v2 library (reusing any verified shared migration
    /// baseline if present).
    JoinExistingV2,
    /// One-time local-only copy-back from an injected read-only legacy source
    /// without binding or publishing to any remote sync destination.
    LegacyLocalCopyBack,
    /// Migrate from an injected read-only legacy source (or join an already
    /// migrated legacy v2 library) into a v2 sync destination.
    LegacyMigrateToV2,
    /// Start fresh from this Mac's verified local library when earlier legacy
    /// Quill files exist in iCloud without any current v2 library (#395).
    FreshStartFromMac,
}

impl RecoveryScenario {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EmptyDestination => "empty_destination",
            Self::JoinExistingV2 => "join_existing_v2",
            Self::LegacyLocalCopyBack => "legacy_local_copy_back",
            Self::LegacyMigrateToV2 => "legacy_migrate_to_v2",
            Self::FreshStartFromMac => "fresh_start_from_mac",
        }
    }

    /// Column value persisted in `sync_recovery_runs.scenario` (schema v18
    /// preserves its original CHECK constraint while `journal.json` retains the
    /// exact scenario variant).
    pub fn db_str(&self) -> &'static str {
        match self {
            Self::FreshStartFromMac => "empty_destination",
            other => other.as_str(),
        }
    }

    pub fn parse(raw: &str) -> RecoveryResult<Self> {
        match raw {
            "empty_destination" => Ok(Self::EmptyDestination),
            "join_existing_v2" => Ok(Self::JoinExistingV2),
            "legacy_local_copy_back" => Ok(Self::LegacyLocalCopyBack),
            "legacy_migrate_to_v2" => Ok(Self::LegacyMigrateToV2),
            "fresh_start_from_mac" => Ok(Self::FreshStartFromMac),
            other => Err(RecoveryError::CorruptState(format!(
                "invalid recovery scenario {other:?}"
            ))),
        }
    }

    pub fn is_local_only(&self) -> bool {
        matches!(self, Self::LegacyLocalCopyBack)
    }

    pub fn is_empty_v2_start(&self) -> bool {
        matches!(self, Self::EmptyDestination | Self::FreshStartFromMac)
    }
}

/// Request parameters for a strictly read-only preview.
#[derive(Debug, Clone)]
pub struct PreviewRequest {
    pub scenario: RecoveryScenario,
    /// Destination key for v2 scenarios (`None` for `LegacyLocalCopyBack`).
    pub destination: Option<DestinationKey>,
    /// Observed active account identity for v2 scenarios (must match
    /// `destination.account_id` before any remote write).
    pub observed_account_id: Option<String>,
    pub protection_mode: ProtectionMode,
    pub runtime_mode: PublicationRuntimeMode,
    /// Optional explicit user selection of a verified remote baseline ID when
    /// competing baselines were previously surfaced (never auto-selected).
    pub explicit_baseline_selection: Option<Sha256Digest>,
}

/// Explicit resolution choice supplied at confirmation for a surfaced conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictDecisionChoice {
    /// Keep the remote/baseline state (or respect the remote/baseline deletion).
    KeepRemoteOrBaseline,
    /// Apply the local value as a new edit authored by this replica.
    KeepLocalAsNewEdit,
    /// Preserve both variants as an M2 conflict (reading position alternate or
    /// competing highlight notes) so the reader can resolve in-app later.
    KeepBothAsConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    AmbiguousFieldDifference,
    ConcurrentLocalAndRemoteEdit,
    DeletedInBaselineWithLocalEdit,
    AnchorMismatch,
    ReadingPositionConflict,
    HighlightNoteConflict,
    DeletionSurvival,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictItem {
    pub conflict_id: String,
    pub kind: ConflictKind,
    pub domain: SyncDomain,
    pub entity_id: String,
    pub field: Option<String>,
    pub local_summary: String,
    pub remote_or_baseline_summary: String,
    pub requires_decision: bool,
    pub allowed_choices: Vec<ConflictDecisionChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoveryBlocker {
    DestinationNotEmpty {
        library_id: String,
        writer_count: usize,
    },
    RemoteLibraryMissing {
        library_id: String,
    },
    AnotherDestinationActive {
        active_library_id: String,
    },
    AccountMismatch {
        expected: String,
        observed: Option<String>,
    },
    IncompleteRemoteMigration {
        baseline_id: String,
        reason: String,
    },
    MissingOrDelayedBaseline {
        detail: String,
    },
    MultipleIncompatibleBaselines {
        candidate_baseline_ids: Vec<String>,
        referenced_baseline_ids: Vec<String>,
    },
    UnverifiableRemoteBaseline {
        object_key: String,
        reason: String,
    },
    IncompatibleRemoteBaseline {
        baseline_id: String,
        reason: String,
    },
    UnsupportedRemoteFormat {
        object_key: String,
        detail: String,
    },
    UnresolvedLegacyMetadata {
        count: usize,
    },
    UnresolvedBookOriginals {
        book_ids: Vec<String>,
    },
    IncompatibleInputs {
        count: usize,
    },
    AnchorConflicts {
        book_ids: Vec<String>,
    },
    UnresolvedOwnership {
        count: usize,
    },
    MissingRequiredSource {
        detail: String,
    },
    SourceAliasesActiveLibrary,
    IncompleteRemoteState {
        detail: String,
    },
    UnverifiableLegacyOperation {
        entity_kind: String,
        entity_id: String,
        reason: String,
    },
    SiblingLibrariesDetected {
        sibling_library_ids: Vec<String>,
    },
    PausedDestinationBlocksBinding {
        provider: String,
        account_id: String,
        library_id: String,
        status: String,
        reason: Option<String>,
    },
    CrossDestinationHistoryConflict {
        blocking_library_ids: Vec<String>,
        reason: String,
    },
    EmptyLocalLibrary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenLocalEditSummary {
    pub domain: SyncDomain,
    pub entity_id: String,
    pub field: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewSummaryCounts {
    pub books_added_from_source: usize,
    pub books_added_from_local: usize,
    pub books_overlapping_identical: usize,
    pub stale_local_rows_covered_by_baseline: usize,
    pub stale_deleted_books_suppressed: usize,
    pub proven_local_unpublished_edits: usize,
    pub unavailable_originals: usize,
    pub conflicts_requiring_decision: usize,
    pub m2_projected_conflicts: usize,
    pub diagnostics: usize,
    pub subsequent_legacy_writes: usize,
    #[serde(default)]
    pub verified_local_books: usize,
    #[serde(default)]
    pub local_highlights: usize,
    #[serde(default)]
    pub local_notes: usize,
}

/// One asset that must be staged into local storage during commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlannedAssetCopy {
    BookFromLegacy {
        book_id: String,
        source_rel_path: String,
        target_rel_path: String,
        content_ref: ContentRef,
    },
    CoverFromLegacy {
        book_id: String,
        source_rel_path: Option<String>,
        inline_bytes: Option<Vec<u8>>,
        content_ref: ContentRef,
    },
    BookFromRemote {
        book_id: String,
        object_key: ObjectKey,
        target_rel_path: String,
        content_ref: ContentRef,
        format: BookFormat,
    },
    CoverFromRemote {
        book_id: String,
        object_key: ObjectKey,
        content_ref: ContentRef,
    },
}

/// Complete read-only preview returned to the caller/UI (and used internally
/// by `commit_recovery` after strict freshness recheck).
#[derive(Debug, Clone)]
pub struct RecoveryPreview {
    pub scenario: RecoveryScenario,
    pub destination: Option<DestinationKey>,
    pub protection_mode: ProtectionMode,
    pub runtime_mode: PublicationRuntimeMode,
    pub preview_fingerprint: Sha256Digest,
    pub local_db_fingerprint: Sha256Digest,
    pub local_files_fingerprint: Sha256Digest,
    pub legacy_source_fingerprint: Option<Sha256Digest>,
    pub remote_listing_fingerprint: Option<Sha256Digest>,
    pub counts: PreviewSummaryCounts,
    pub discovered_sibling_libraries: Vec<LibraryId>,
    pub established_or_joined_baseline_id: Option<Sha256Digest>,
    pub will_publish_new_baseline: bool,
    pub already_migrated_repeat_join: bool,
    pub books_to_add_locally: Vec<String>,
    pub books_to_upload_from_local: Vec<String>,
    pub suppressed_deleted_book_ids: Vec<String>,
    pub proven_local_edits: Vec<ProvenLocalEditSummary>,
    pub unresolved: Vec<UnresolvedItem>,
    pub diagnostics: Vec<RecoveryDiagnostic>,
    pub conflicts: Vec<ConflictItem>,
    pub subsequent_legacy_writes: Vec<SubsequentLegacyWrite>,
    pub blockers: Vec<RecoveryBlocker>,
    pub can_commit: bool,
    pub local_book_ids: BTreeSet<String>,
    pub source_or_remote_book_ids: BTreeSet<String>,
    /// Full deterministic M2 projection of the previewed candidate state
    /// (exposes alternate reading positions, competing highlight notes, and
    /// deletion survivals without mutating SQLite).
    pub projected_preview: ReplicaProjection,
    // Internal execution plan re-derived/verified at commit:
    pub(crate) encoded_baseline: Option<EncodedMigrationBaseline>,
    pub(crate) planned_asset_copies: Vec<PlannedAssetCopy>,
    pub(crate) remote_writer_ids: BTreeSet<WriterId>,
    pub(crate) remote_state: ReplicaState,
}

/// Compute a read-only preview of a recovery, migration, or join flow.
///
/// Strict guarantees:
/// - Contacts `legacy_source` and/or `provider` ONLY when passed explicitly by
///   the caller for the chosen scenario.
/// - Performs ZERO writes to originals, active `quill.db`, local files,
///   capture state, destination binding, or remote objects.
pub fn preview_recovery<P: SyncObjectProvider>(
    db: &Db,
    request: &PreviewRequest,
    legacy_source: Option<&dyn LegacySource>,
    provider: Option<&P>,
) -> RecoveryResult<RecoveryPreview> {
    preview_recovery_with_account_switch(db, request, legacy_source, provider, None)
}

/// Like [`preview_recovery`], with an optional explicitly-confirmed previous
/// paused destination allowed for an account switch (still blocking if that
/// previous destination holds an unresolved staged generation).
pub fn preview_recovery_with_account_switch<P: SyncObjectProvider>(
    db: &Db,
    request: &PreviewRequest,
    legacy_source: Option<&dyn LegacySource>,
    provider: Option<&P>,
    allow_account_switch_from: Option<&DestinationKey>,
) -> RecoveryResult<RecoveryPreview> {
    if !request.scenario.is_local_only() {
        validate_protection_mode_for_runtime(request.protection_mode, request.runtime_mode)?;
        if let Some(prov) = provider {
            prov.validate_runtime_and_protection_mode(
                request.protection_mode,
                request.runtime_mode,
            )?;
        }
    }

    let local = inventory_local_library(db)?;
    let mut blockers = Vec::new();
    let mut unresolved = local.unresolved.clone();
    if request.scenario == RecoveryScenario::FreshStartFromMac {
        // Fresh start uploads only the verified current local library and never
        // replays retired `_pending_publish` rows from an earlier sync engine.
        unresolved.retain(|u| !matches!(u, UnresolvedItem::MalformedPendingEvent { .. }));
    }
    let mut diagnostics = local.diagnostics.clone();
    let mut conflicts = Vec::new();
    let mut subsequent_legacy_writes = Vec::new();
    let mut discovered_sibling_libraries = Vec::new();

    if let Some(ref active) = local.active_destination {
        if let Some(ref target) = request.destination {
            if active.destination != *target {
                blockers.push(RecoveryBlocker::AnotherDestinationActive {
                    active_library_id: active.destination.library_id.as_str().to_string(),
                });
            }
        } else if request.scenario.is_local_only() {
            // Local-only copy-back does not bind any destination; warn/block if
            // another sync destination is actively bound so we never silently
            // mutate a bound library behind its worker.
            blockers.push(RecoveryBlocker::AnotherDestinationActive {
                active_library_id: active.destination.library_id.as_str().to_string(),
            });
        }
    }

    let mut destination_isolation_safe = true;
    if !request.scenario.is_local_only() {
        if let Some(ref dest) = request.destination {
            let iso = {
                let conn = db.reader();
                check_destination_isolation_on(&conn, dest)?
            };
            if !iso.safe {
                destination_isolation_safe = false;
                blockers.push(RecoveryBlocker::CrossDestinationHistoryConflict {
                    blocking_library_ids: iso.foreign_library_ids,
                    reason: iso.reason.unwrap_or_else(|| {
                        "local single-library sync history belongs to another destination or cannot be proved isolated"
                            .to_string()
                    }),
                });
            }

            // Refuse fresh binding when a prior row for this provider is paused
            // (`paused_account_mismatch` or `paused_unsupported`) even with zero
            // staged objects, matching M4b's explicit account-switch consent gate.
            let paused_rows: Vec<(String, String, String, String, Option<String>)> = {
                let conn = db.reader();
                let mut stmt = conn.prepare(
                    "SELECT provider, account_id, library_id, status, pause_reason
                     FROM sync_destinations
                     WHERE provider = ?1
                       AND status IN ('paused_account_mismatch', 'paused_unsupported')
                     ORDER BY account_id ASC, library_id ASC",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![dest.provider], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for (provider, account_id, library_id, status, reason) in paused_rows {
                let is_allowed_switch_source = status == "paused_account_mismatch"
                    && allow_account_switch_from.is_some_and(|prev| {
                        prev.provider == provider
                            && prev.account_id == account_id
                            && prev.library_id.as_str() == library_id
                    });
                if is_allowed_switch_source {
                    // Pending unpublished staged generation on the previous
                    // account MUST remain preserved and still blocks switching!
                    let has_unresolved_stage: bool = {
                        let conn = db.reader();
                        conn.query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM sync_staged_generations
                                WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
                            )",
                            rusqlite::params![&provider, &account_id, &library_id],
                            |r| r.get(0),
                        )?
                    };
                    if !has_unresolved_stage {
                        continue;
                    }
                    blockers.push(RecoveryBlocker::PausedDestinationBlocksBinding {
                        provider,
                        account_id,
                        library_id,
                        status,
                        reason: Some("other_destination_has_unresolved_stage".to_string()),
                    });
                    continue;
                }
                blockers.push(RecoveryBlocker::PausedDestinationBlocksBinding {
                    provider,
                    account_id,
                    library_id,
                    status,
                    reason,
                });
            }

            match request.observed_account_id.as_deref() {
                Some(observed) if observed == dest.account_id => {}
                other => {
                    blockers.push(RecoveryBlocker::AccountMismatch {
                        expected: dest.account_id.clone(),
                        observed: other.map(str::to_string),
                    });
                }
            }
        }
    }

    // 1. Optional legacy source inventory (REQUIRED for legacy scenarios, and
    //    refused if the source directory aliases or nests with the active DB dir).
    let legacy_inv = match request.scenario {
        RecoveryScenario::LegacyLocalCopyBack | RecoveryScenario::LegacyMigrateToV2 => {
            match legacy_source {
                Some(src) => {
                    if let Some(src_root) = src.source_root_path() {
                        let active_books = db.data_dir.join("books");
                        let active_covers = db.data_dir.join("covers");
                        let src_books = src_root.join("books");
                        let src_covers = src_root.join("covers");
                        if paths_alias_or_nest(src_root, &db.data_dir)
                            || paths_alias_or_nest(src_root, &active_books)
                            || paths_alias_or_nest(src_root, &active_covers)
                            || (src_books.exists()
                                && paths_alias_or_nest(&src_books, &active_books))
                            || (src_covers.exists()
                                && paths_alias_or_nest(&src_covers, &active_covers))
                        {
                            blockers.push(RecoveryBlocker::SourceAliasesActiveLibrary);
                        }
                    }
                    if blockers
                        .iter()
                        .any(|b| matches!(b, RecoveryBlocker::SourceAliasesActiveLibrary))
                    {
                        None
                    } else {
                        Some(inventory_legacy_source(src)?)
                    }
                }
                None => {
                    blockers.push(RecoveryBlocker::MissingRequiredSource {
                        detail: format!(
                            "scenario {:?} requires an explicitly selected legacy source",
                            request.scenario.as_str()
                        ),
                    });
                    None
                }
            }
        }
        RecoveryScenario::EmptyDestination
        | RecoveryScenario::FreshStartFromMac
        | RecoveryScenario::JoinExistingV2 => None,
    };

    if let Some(ref linv) = legacy_inv {
        unresolved.extend(linv.unresolved.clone());
        diagnostics.extend(linv.diagnostics.clone());
        if linv.has_blocking_metadata_uncertainty() {
            let count = linv
                .unresolved
                .iter()
                .filter(|u| {
                    matches!(
                        u,
                        UnresolvedItem::IncompleteSourceListing { .. }
                            | UnresolvedItem::EvictedLegacyMetadata { .. }
                            | UnresolvedItem::UnavailableLegacyMetadata { .. }
                            | UnresolvedItem::MalformedLegacyMetadata { .. }
                            | UnresolvedItem::MalformedLegacyLogLine { .. }
                            | UnresolvedItem::MalformedLegacyEvent { .. }
                    )
                })
                .count();
            blockers.push(RecoveryBlocker::UnresolvedLegacyMetadata { count });
        }
    }

    // 2. Optional remote v2 inspection (NEVER called for LegacyLocalCopyBack!).
    let mut remote_state = ReplicaState::new();
    let mut remote_writer_ids = BTreeSet::new();
    let mut remote_listing_fp: Option<Sha256Digest> = None;
    let mut baseline_discovery = RemoteBaselineDiscovery::None;

    if !request.scenario.is_local_only() {
        let Some(ref dest) = request.destination else {
            return Err(RecoveryError::CorruptState(
                "v2 recovery scenario requires destination".to_string(),
            ));
        };
        let Some(prov) = provider else {
            return Err(RecoveryError::CorruptState(
                "v2 recovery scenario requires provider".to_string(),
            ));
        };

        // Discover sibling libraries and list this bound library's objects (read-only!).
        let lib_prefix = ObjectKey::library_prefix(&dest.library_id);
        let mut sibling_set: BTreeSet<LibraryId> = prov
            .discover_sibling_libraries()?
            .into_iter()
            .filter(|id| id != &dest.library_id)
            .collect();
        let mut lib_entries = prov.list_prefix(&lib_prefix)?;
        // Also support container-wide listing on providers like `SimulatedProvider`
        // whose `discover_sibling_libraries` is not bound to a single library.
        match prov.list_prefix("v2/libraries/") {
            Ok(all_v2_entries) => {
                for entry in &all_v2_entries {
                    if entry.key.library_id() != &dest.library_id {
                        sibling_set.insert(entry.key.library_id().clone());
                    }
                }
            }
            Err(ProviderError::InvalidPrefix { .. }) => {}
            Err(err) => return Err(err.into()),
        }
        lib_entries.sort_by_key(|a| a.key.as_str());
        let mut listing_hasher = Sha256::new();
        for entry in &lib_entries {
            listing_hasher.update(entry.key.as_str().as_bytes());
            listing_hasher.update(entry.meta.byte_length.to_be_bytes());
            listing_hasher.update(entry.meta.digest.as_bytes());
        }
        discovered_sibling_libraries = sibling_set.into_iter().collect();
        for sib in &discovered_sibling_libraries {
            listing_hasher.update(b"sibling:");
            listing_hasher.update(sib.as_str().as_bytes());
        }
        if !discovered_sibling_libraries.is_empty() {
            blockers.push(RecoveryBlocker::SiblingLibrariesDetected {
                sibling_library_ids: discovered_sibling_libraries
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            });
        }
        let l_digest = listing_hasher.finalize();
        let l_hex: String = l_digest.iter().map(|b| format!("{b:02x}")).collect();
        remote_listing_fp = Some(Sha256Digest::parse_canonical(&format!("sha256:{l_hex}"))?);

        match reconstruct_library_view_with_mode(
            prov,
            &dest.library_id,
            Some(request.protection_mode),
        ) {
            Ok((state, scans)) => {
                for (wid, scan) in &scans {
                    if scan.selected.is_none() || !scan.skipped_incomplete.is_empty() {
                        let detail = format!(
                            "remote writer {wid} has incomplete or unverifiable generation(s) (selected={}, skipped_incomplete={})",
                            scan.selected.is_some(),
                            scan.skipped_incomplete.len()
                        );
                        unresolved.push(UnresolvedItem::IncompleteSourceListing {
                            reason: detail.clone(),
                        });
                        blockers.push(RecoveryBlocker::IncompleteRemoteState { detail });
                    }
                }
                remote_state = state;
                remote_writer_ids = scans
                    .iter()
                    .filter_map(|(wid, scan)| scan.selected.is_some().then_some(*wid))
                    .collect();
            }
            Err(ReconstructError::Format(err)) => {
                diagnostics.push(RecoveryDiagnostic::UnsupportedRemoteFormat {
                    object_key: ObjectKey::library_prefix(&dest.library_id),
                    detail: err.to_string(),
                });
                blockers.push(RecoveryBlocker::UnsupportedRemoteFormat {
                    object_key: ObjectKey::library_prefix(&dest.library_id),
                    detail: err.to_string(),
                });
            }
            Err(err) => return Err(RecoveryError::Reconstruct(err)),
        }

        baseline_discovery = discover_and_verify_remote_baselines(
            prov,
            &dest.library_id,
            request.runtime_mode,
            &remote_state,
            &remote_writer_ids,
        )?;

        let writers_prefix = format!("v2/libraries/{}/writers/", dest.library_id.as_str());
        if let Some(reason) = prov.unresolved_discovery_reason(&lib_prefix) {
            let detail =
                format!("incomplete or unresolved remote discovery under {lib_prefix}: {reason}");
            unresolved.push(UnresolvedItem::IncompleteSourceListing {
                reason: detail.clone(),
            });
            blockers.push(RecoveryBlocker::IncompleteRemoteState { detail });
        } else if prov.has_unresolved_placeholders(&writers_prefix) {
            let detail = format!(
                "unresolved remote writer placeholder(s) remain under {writers_prefix}"
            );
            unresolved.push(UnresolvedItem::IncompleteSourceListing {
                reason: detail.clone(),
            });
            blockers.push(RecoveryBlocker::IncompleteRemoteState { detail });
        }

        if request.scenario.is_empty_v2_start()
            && (!remote_writer_ids.is_empty()
                || !matches!(baseline_discovery, RemoteBaselineDiscovery::None))
        {
            blockers.push(RecoveryBlocker::DestinationNotEmpty {
                library_id: dest.library_id.as_str().to_string(),
                writer_count: remote_writer_ids.len(),
            });
        }

        if request.scenario == RecoveryScenario::JoinExistingV2
            && remote_writer_ids.is_empty()
            && matches!(baseline_discovery, RemoteBaselineDiscovery::None)
        {
            blockers.push(RecoveryBlocker::RemoteLibraryMissing {
                library_id: dest.library_id.as_str().to_string(),
            });
        }

        // Reject unverified/partial remote objects or placeholders under an
        // EmptyDestination, FreshStartFromMac, or LegacyMigrateToV2 target when
        // neither a verified writer nor a verified migration baseline exists yet
        // (prevents writing into an incomplete upload or foreign partial folder).
        if matches!(
            request.scenario,
            RecoveryScenario::EmptyDestination
                | RecoveryScenario::FreshStartFromMac
                | RecoveryScenario::LegacyMigrateToV2
        ) && (!lib_entries.is_empty()
            || prov.has_unresolved_placeholders(&lib_prefix)
            || prov.has_unconfirmed_objects(&lib_prefix))
            && remote_writer_ids.is_empty()
            && matches!(baseline_discovery, RemoteBaselineDiscovery::None)
        {
            let detail = format!(
                "unverified or partial remote files exist under {lib_prefix} without a verified writer or migration baseline"
            );
            unresolved.push(UnresolvedItem::IncompleteSourceListing {
                reason: detail.clone(),
            });
            blockers.push(RecoveryBlocker::IncompleteRemoteState { detail });
        }

        // Verify remote book & cover blob availability BEFORE allowing commit
        // so missing/corrupt remote assets block join before activating sync!
        let remote_proj_check = remote_state.project();
        let mut missing_remote_book_ids = Vec::new();
        for (book_id, bp) in &remote_proj_check.books {
            let local_file_ok = local
                .library
                .books
                .get(book_id)
                .and_then(|b| b.file_asset.content_ref())
                .is_some_and(|lf| *lf == bp.file_ref);
            if !local_file_ok {
                let digest = Sha256Digest::parse_canonical(&bp.file_ref.digest)?;
                let blob_key = ObjectKey::blob(dest.library_id.clone(), digest.clone());
                match prov.head(&blob_key) {
                    Ok(Some(meta))
                        if meta.byte_length == bp.file_ref.byte_length && meta.digest == digest => {}
                    Ok(Some(meta)) => {
                        missing_remote_book_ids.push(book_id.clone());
                        unresolved.push(UnresolvedItem::UnavailableBookOriginal {
                            book_id: book_id.clone(),
                            reason: format!(
                                "remote blob metadata mismatch: expected {} ({} bytes), got {} ({} bytes)",
                                bp.file_ref.digest, bp.file_ref.byte_length, meta.digest, meta.byte_length
                            ),
                        });
                    }
                    Ok(None) => {
                        missing_remote_book_ids.push(book_id.clone());
                        unresolved.push(UnresolvedItem::MissingBookOriginal {
                            book_id: book_id.clone(),
                        });
                    }
                    Err(ProviderError::Transient { reason, .. }) => {
                        missing_remote_book_ids.push(book_id.clone());
                        unresolved.push(UnresolvedItem::UnavailableBookOriginal {
                            book_id: book_id.clone(),
                            reason,
                        });
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            if let Some(ref cref) = bp.cover_ref {
                let local_cov_ok = local
                    .library
                    .books
                    .get(book_id)
                    .and_then(|b| b.cover_asset.as_ref())
                    .and_then(VerifiedAssetState::content_ref)
                    .is_some_and(|lc| lc == cref);
                if !local_cov_ok {
                    let digest = Sha256Digest::parse_canonical(&cref.digest)?;
                    let blob_key = ObjectKey::blob(dest.library_id.clone(), digest.clone());
                    match prov.head(&blob_key) {
                        Ok(Some(meta))
                            if meta.byte_length == cref.byte_length && meta.digest == digest => {}
                        Err(ProviderError::Transient { reason, .. }) => {
                            unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                                book_id: book_id.clone(),
                                reason,
                            });
                        }
                        Ok(_) => {
                            unresolved.push(UnresolvedItem::UnavailableCoverOriginal {
                                book_id: book_id.clone(),
                                reason: format!(
                                    "remote cover blob {} missing or size/digest mismatched",
                                    cref.digest
                                ),
                            });
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
        }
        if !missing_remote_book_ids.is_empty() {
            blockers.push(RecoveryBlocker::UnresolvedBookOriginals {
                book_ids: missing_remote_book_ids,
            });
        }
    }

    // 3. Resolve authoritative MigrationBaseline (either discovered remotely or
    //    newly constructed from verified legacy source).
    let mut encoded_baseline: Option<EncodedMigrationBaseline> = None;
    let mut will_publish_new_baseline = false;

    match &baseline_discovery {
        RemoteBaselineDiscovery::SingleVerified { candidate } => {
            if !candidate.referenced_by_remote_writers && remote_writer_ids.is_empty() {
                // Interrupted first migration: baseline uploaded remotely before
                // writer generation 1 confirmed!
                if request.scenario == RecoveryScenario::JoinExistingV2 {
                    blockers.push(RecoveryBlocker::IncompleteRemoteMigration {
                        baseline_id: candidate.baseline_id.as_prefixed_str(),
                        reason: "remote migration baseline exists with zero confirmed writer manifests"
                            .to_string(),
                    });
                }
            }
            // Preserve the exact verified remote object identity without re-encoding!
            encoded_baseline = Some(EncodedMigrationBaseline {
                baseline: candidate.baseline.clone(),
                baseline_id: candidate.baseline_id.clone(),
                object_key: candidate.object_key.clone(),
                bytes: candidate.raw_bytes.clone(),
                baseline_state: candidate.baseline_state.clone(),
            });
        }
        RemoteBaselineDiscovery::MissingOrDelayed {
            suspected_baseline_writers,
        } => {
            let detail = if suspected_baseline_writers.is_empty() {
                "migration baseline under migrations/ is missing, delayed, or still an unresolved remote placeholder".to_string()
            } else {
                format!(
                    "remote writers reference {} synthetic/unlisted writer(s) with no verified baseline under migrations/",
                    suspected_baseline_writers.len()
                )
            };
            blockers.push(RecoveryBlocker::MissingOrDelayedBaseline { detail });
        }
        RemoteBaselineDiscovery::IncompatibleWithRemote { candidate, reason } => {
            blockers.push(RecoveryBlocker::IncompatibleRemoteBaseline {
                baseline_id: candidate.baseline_id.as_prefixed_str(),
                reason: reason.clone(),
            });
        }
        RemoteBaselineDiscovery::MultipleIncompatible { candidates } => {
            let candidate_ids: Vec<String> = candidates
                .iter()
                .map(|c| c.baseline_id.as_prefixed_str())
                .collect();
            let referenced_ids: Vec<String> = candidates
                .iter()
                .filter(|c| c.referenced_by_remote_writers)
                .map(|c| c.baseline_id.as_prefixed_str())
                .collect();
            if let Some(ref explicit_id) = request.explicit_baseline_selection {
                if let Some(chosen) = candidates
                    .iter()
                    .find(|c| &c.baseline_id == explicit_id && c.compatible_with_remote_state)
                {
                    encoded_baseline = Some(EncodedMigrationBaseline {
                        baseline: chosen.baseline.clone(),
                        baseline_id: chosen.baseline_id.clone(),
                        object_key: chosen.object_key.clone(),
                        bytes: chosen.raw_bytes.clone(),
                        baseline_state: chosen.baseline_state.clone(),
                    });
                } else {
                    blockers.push(RecoveryBlocker::MultipleIncompatibleBaselines {
                        candidate_baseline_ids: candidate_ids,
                        referenced_baseline_ids: referenced_ids,
                    });
                }
            } else {
                // NEVER pick by list order!
                blockers.push(RecoveryBlocker::MultipleIncompatibleBaselines {
                    candidate_baseline_ids: candidate_ids,
                    referenced_baseline_ids: referenced_ids,
                });
            }
        }
        RemoteBaselineDiscovery::Unverifiable { object_key, reason } => {
            blockers.push(RecoveryBlocker::UnverifiableRemoteBaseline {
                object_key: object_key.as_str(),
                reason: reason.clone(),
            });
        }
        RemoteBaselineDiscovery::None => {
            // If joining an existing non-empty v2 library WITHOUT any baseline,
            // and the local library has legacy evidence, refuse to silently
            // treat stale legacy rows as brand-new local edits — EXCEPT when
            // this device is ALREADY a provable, isolated non-baseline v2
            // member returning to THIS exact destination (for example,
            // reconnecting to its own `empty_destination` library after
            // Disconnect even though untouched legacy `updated_by_device`
            // markers remain on local rows).
            if request.scenario == RecoveryScenario::JoinExistingV2
                && !remote_writer_ids.is_empty()
                && local.has_legacy_evidence()
                && !local.is_empty()
            {
                let already_non_baseline_member = match request.destination.as_ref() {
                    Some(dest) => {
                        let conn = db.reader();
                        is_existing_non_baseline_v2_member_on(
                            &conn,
                            dest,
                            &local,
                            &remote_writer_ids,
                            destination_isolation_safe,
                        )?
                    }
                    None => false,
                };
                if !already_non_baseline_member {
                    blockers.push(RecoveryBlocker::MissingOrDelayedBaseline {
                        detail: "local library carries legacy sync evidence but remote v2 library has no verified migration baseline".to_string(),
                    });
                }
            }
        }
    }

    // Check subsequent legacy writes whenever an existing remote baseline is
    // present alongside either a required `legacy_inv` or an optional read-only
    // `legacy_source` during `JoinExistingV2` (audit-only, never auto-merged!).
    // Also audit unmigrated older-client legacy writers when joining a v2
    // library that has no migration baseline (e.g. originally created via
    // `EmptyDestination` while an older client still writes legacy files).
    // Propagate read errors, surface incomplete audit metadata, and keep the
    // audit inventory fingerprint so commit-time recheck detects any legacy
    // log/snapshot change between preview and confirm!
    let mut audit_legacy_inv: Option<LegacySourceInventory> = None;
    if let Some(ref enc) = encoded_baseline {
        if let Some(ref linv) = legacy_inv {
            subsequent_legacy_writes = detect_subsequent_legacy_writes(&enc.baseline, linv);
        } else if request.scenario == RecoveryScenario::JoinExistingV2 {
            if let Some(src) = legacy_source {
                let safe_non_aliasing = src.source_root_path().is_none_or(|src_root| {
                    !paths_alias_or_nest(src_root, &db.data_dir)
                });
                if safe_non_aliasing {
                    let audit_inv = inventory_legacy_source(src)?;
                    subsequent_legacy_writes =
                        detect_subsequent_legacy_writes(&enc.baseline, &audit_inv);
                    audit_legacy_inv = Some(audit_inv);
                }
            }
        }
    } else if request.scenario == RecoveryScenario::JoinExistingV2 {
        if let Some(src) = legacy_source {
            let safe_non_aliasing = src.source_root_path().is_none_or(|src_root| {
                !paths_alias_or_nest(src_root, &db.data_dir)
            });
            if safe_non_aliasing {
                let audit_inv = inventory_legacy_source(src)?;
                for (dev_hash, cov) in &audit_inv.writer_coverage {
                    subsequent_legacy_writes.push(SubsequentLegacyWrite::NewLegacyDevice {
                        device_id_hash: dev_hash.clone(),
                        event_count: cov.event_count,
                        has_snapshot: cov.snapshot_id.is_some(),
                    });
                }
                audit_legacy_inv = Some(audit_inv);
            }
        }
    }
    // Only block JoinExistingV2 on unreadable/evicted legacy audit metadata when
    // a shared migration baseline exists. A fresh-started or empty-destination v2
    // library deliberately ignores earlier unreadable/incompatible legacy files,
    // so another clean Mac joining that v2 library must stay unblocked while still
    // recording `subsequent_legacy_writes` and the audit fingerprint.
    if encoded_baseline.is_some() {
        if let Some(ref audit_inv) = audit_legacy_inv {
            let mut audit_meta_issues = 0usize;
            for item in &audit_inv.unresolved {
                if matches!(
                    item,
                    UnresolvedItem::IncompleteSourceListing { .. }
                        | UnresolvedItem::EvictedLegacyMetadata { .. }
                        | UnresolvedItem::UnavailableLegacyMetadata { .. }
                        | UnresolvedItem::MalformedLegacyMetadata { .. }
                        | UnresolvedItem::MalformedLegacyLogLine { .. }
                        | UnresolvedItem::MalformedLegacyEvent { .. }
                ) {
                    audit_meta_issues += 1;
                    unresolved.push(item.clone());
                }
            }
            if audit_meta_issues > 0 {
                blockers.push(RecoveryBlocker::UnresolvedLegacyMetadata {
                    count: audit_meta_issues,
                });
            }
        }
    }

    // Build a new deterministic baseline if we are establishing one from a
    // legacy source (LegacyMigrateToV2 on empty v2 destination, or
    // LegacyLocalCopyBack using a synthetic local-only library id).
    if encoded_baseline.is_none() {
        if let Some(ref linv) = legacy_inv {
            let synth_lib_id = request
                .destination
                .as_ref()
                .map(|d| d.library_id.clone())
                .unwrap_or_else(|| LibraryId::parse("local-copy-back").expect("static id"));

            // Gather fallback local verified asset refs for books whose bytes
            // live locally (e.g. a book in legacy metadata whose file is already
            // locally readable) while strictly flagging missing/evicted books.
            let mut fallback_assets: BTreeMap<String, (ContentRef, Option<ContentRef>)> =
                BTreeMap::new();
            let mut unresolved_book_ids = Vec::new();
            for (book_id, lb) in &linv.library.books {
                let has_legacy_file = lb.file_asset.content_ref().is_some();
                if !has_legacy_file {
                    if let Some(local_b) = local.library.books.get(book_id) {
                        if let Some(fref) = local_b.file_asset.content_ref() {
                            let cref = local_b
                                .cover_asset
                                .as_ref()
                                .and_then(VerifiedAssetState::content_ref)
                                .cloned();
                            fallback_assets.insert(book_id.clone(), (fref.clone(), cref));
                            continue;
                        }
                    }
                    unresolved_book_ids.push(book_id.clone());
                } else if let Some(local_b) = local.library.books.get(book_id) {
                    if let (Some(lf), Some(rf)) =
                        (local_b.file_asset.content_ref(), lb.file_asset.content_ref())
                    {
                        if lf != rf {
                            conflicts.push(ConflictItem {
                                conflict_id: format!("book:{book_id}:anchor"),
                                kind: ConflictKind::AnchorMismatch,
                                domain: SyncDomain::Books,
                                entity_id: book_id.clone(),
                                field: Some("file_ref".to_string()),
                                local_summary: format!("{} ({} bytes)", lf.digest, lf.byte_length),
                                remote_or_baseline_summary: format!(
                                    "{} ({} bytes)",
                                    rf.digest, rf.byte_length
                                ),
                                requires_decision: true,
                                allowed_choices: vec![],
                            });
                        }
                    }
                }
            }
            if !unresolved_book_ids.is_empty() {
                blockers.push(RecoveryBlocker::UnresolvedBookOriginals {
                    book_ids: unresolved_book_ids,
                });
            } else if diagnostics.is_empty() && !linv.has_blocking_metadata_uncertainty() {
                let mode_for_build = if request.scenario.is_local_only() {
                    ProtectionMode::UnencryptedTestDraft
                } else {
                    request.protection_mode
                };
                let rt_for_build = if request.scenario.is_local_only() {
                    PublicationRuntimeMode::OfflineSimulator
                } else {
                    request.runtime_mode
                };
                let enc = build_migration_baseline(
                    &synth_lib_id,
                    mode_for_build,
                    rt_for_build,
                    &linv.library,
                    &linv.writer_coverage,
                    &fallback_assets,
                )?;
                encoded_baseline = Some(enc);
                will_publish_new_baseline = !request.scenario.is_local_only();
            }
        }
    }

    // Check for missing/unreadable local books (and empty local library for
    // FreshStartFromMac) when no legacy/remote source provides them.
    if request.scenario.is_empty_v2_start() {
        if request.scenario == RecoveryScenario::FreshStartFromMac
            && local.library.books.is_empty()
        {
            blockers.push(RecoveryBlocker::EmptyLocalLibrary);
        }
        let mut missing_or_unavailable_books = Vec::new();
        for (book_id, b) in &local.library.books {
            match &b.file_asset {
                VerifiedAssetState::Verified { .. } => {}
                VerifiedAssetState::Missing { .. } => {
                    missing_or_unavailable_books.push(book_id.clone());
                    unresolved.push(UnresolvedItem::MissingBookOriginal {
                        book_id: book_id.clone(),
                    });
                }
                VerifiedAssetState::EvictedPlaceholder { .. } => {
                    missing_or_unavailable_books.push(book_id.clone());
                    unresolved.push(UnresolvedItem::EvictedBookOriginal {
                        book_id: book_id.clone(),
                    });
                }
                VerifiedAssetState::Unavailable { reason, .. }
                | VerifiedAssetState::Invalid { reason, .. } => {
                    missing_or_unavailable_books.push(book_id.clone());
                    unresolved.push(UnresolvedItem::UnavailableBookOriginal {
                        book_id: book_id.clone(),
                        reason: reason.clone(),
                    });
                }
            }
        }
        if !missing_or_unavailable_books.is_empty() {
            blockers.push(RecoveryBlocker::UnresolvedBookOriginals {
                book_ids: missing_or_unavailable_books,
            });
        }
    }

    // 4. Classify local rows against (encoded_baseline, remote_state) and
    //    compute the preview candidate ReplicaState, counts, asset copy plan,
    //    and M2 conflict projection (purely in memory!).
    let mut counts = PreviewSummaryCounts {
        verified_local_books: local
            .library
            .books
            .values()
            .filter(|b| b.file_asset.content_ref().is_some())
            .count(),
        local_highlights: local.library.highlights.len(),
        local_notes: local
            .library
            .highlights
            .values()
            .filter(|h| h.note.as_deref().is_some_and(|n| !n.trim().is_empty()))
            .count(),
        ..PreviewSummaryCounts::default()
    };
    let mut books_to_add_locally = Vec::new();
    let mut books_to_upload_from_local = Vec::new();
    let mut suppressed_deleted_book_ids = Vec::new();
    let mut proven_local_edits = Vec::new();
    let mut planned_asset_copies = Vec::new();

    let baseline_ref = encoded_baseline.as_ref().map(|e| &e.baseline);
    let already_migrated_repeat_join = match (&request.destination, &encoded_baseline) {
        (Some(dest), Some(enc)) => local
            .stored_baseline_ids
            .get(dest.library_id.as_str())
            .is_some_and(|set| set.contains(&enc.baseline_id.as_prefixed_str())),
        (None, Some(enc)) => local
            .stored_baseline_ids
            .get(&enc.baseline.library_id)
            .is_some_and(|set| set.contains(&enc.baseline_id.as_prefixed_str())),
        _ => false,
    };

    // Base merged ReplicaState starts from remote v2 state merged with baseline
    // state (if any).
    let mut candidate_state = remote_state.clone();
    if let Some(ref enc) = encoded_baseline {
        // Merge baseline_state only if remote_state does not already conflict;
        // if remote_state is empty (first migration or local copy-back), this
        // seeds candidate_state cleanly with the deterministic baseline registers.
        if let Err(err) = candidate_state.merge_into(&enc.baseline_state) {
            blockers.push(RecoveryBlocker::IncompatibleRemoteBaseline {
                baseline_id: enc.baseline_id.as_prefixed_str(),
                reason: err.to_string(),
            });
        }
    }

    // Track local books/covers that already exist in legacy/remote vs local-only.
    // Once a device is already actively capturing v2 history, NEVER replay
    // pre-migration legacy `_pending_publish` or legacy `_tombstones`!
    // When destination isolation failed (`!destination_isolation_safe`), NEVER
    // treat another destination's `dirty_revisions` as proven edits against
    // this target destination!
    let local_already_v2 = local
        .local_sync_state
        .as_ref()
        .is_some_and(|s| s.capture_state != CaptureState::Inactive);
    let pending_index =
        if local_already_v2 || request.scenario == RecoveryScenario::FreshStartFromMac {
            PendingEventIndex::default()
        } else {
            index_pending_events(&local.pending_events)
        };
    let dirty_index = if destination_isolation_safe {
        index_dirty_revisions(&local.dirty_revisions)
    } else {
        DirtyIndex::default()
    };
    let baseline_writer = baseline_ref
        .map(MigrationBaseline::parsed_baseline_writer_id)
        .transpose()?;

    // Seed no-clobber path occupancy with ALL disk occupants (including orphans)
    // plus every existing local SQLite book row path (case-insensitively).
    let mut occupied_book_paths = local.disk_book_paths.clone();
    let mut local_row_path_counts: BTreeMap<String, usize> = BTreeMap::new();
    for b in local.library.books.values() {
        let key = canonical_rel_path_key(&b.file_path);
        *local_row_path_counts.entry(key.clone()).or_insert(0) += 1;
        if b.file_asset.content_ref().is_some() {
            occupied_book_paths.insert(key);
        }
    }

    // Re-evaluate local orphan ownership against the combined (local + candidate +
    // baseline) view: only drop a local orphan warning when its parent actually
    // exists or is tombstoned in candidate_state/baseline; any remaining orphan
    // blocks commit so projection can never silently discard unowned data.
    unresolved.retain(|item| match item {
        UnresolvedItem::OrphanAnnotation {
            origin,
            entity_kind,
            missing_parent_id,
            ..
        } if origin == "local" => {
            let parent_resolved = match entity_kind.as_str() {
                "highlight" | "bookmark" | "vocab_word" | "chat" => {
                    candidate_state.books.contains_key(missing_parent_id)
                        || baseline_ref
                            .and_then(|b| b.tombstone_ts("book", missing_parent_id))
                            .is_some()
                }
                "chat_message" => {
                    candidate_state.chats.contains_key(missing_parent_id)
                        || baseline_ref
                            .and_then(|b| b.tombstone_ts("chat", missing_parent_id))
                            .is_some()
                }
                _ => false,
            };
            !parent_resolved
        }
        UnresolvedItem::BrokenCollectionLink {
            origin,
            collection_id,
            book_id,
        } if origin == "local" => {
            let col_ok = local.library.collections.contains_key(collection_id)
                || candidate_state.collections.contains_key(collection_id)
                || baseline_ref
                    .and_then(|b| b.tombstone_ts("collection", collection_id))
                    .is_some();
            let book_ok = local.library.books.contains_key(book_id)
                || candidate_state.books.contains_key(book_id)
                || baseline_ref
                    .and_then(|b| b.tombstone_ts("book", book_id))
                    .is_some();
            !(col_ok && book_ok)
        }
        _ => true,
    });

    // Inspect books in candidate_state (from baseline / remote).
    let allow_keep_both = !request.scenario.is_local_only();
    let candidate_projection_before_local = candidate_state.project();
    let dest_library_id = request.destination.as_ref().map(|d| &d.library_id);
    for (book_id, bp) in &candidate_projection_before_local.books {
        match local.library.books.get(book_id) {
            None => {
                // Book exists in remote/legacy and is absent locally -> addition!
                // Check if local has a proven or unverifiable unpublished delete.
                match classify_local_delete(
                    &local,
                    &pending_index,
                    baseline_ref,
                    &candidate_state,
                    baseline_writer,
                    "book",
                    book_id,
                ) {
                    LocalDeleteDisposition::ProvenSafeToApply => {
                        proven_local_edits.push(ProvenLocalEditSummary {
                            domain: SyncDomain::Books,
                            entity_id: book_id.clone(),
                            field: Some("lifecycle".to_string()),
                            reason: "proven unpublished local book deletion".to_string(),
                        });
                    }
                    LocalDeleteDisposition::Unverifiable(reason) => {
                        blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                            entity_kind: "book".to_string(),
                            entity_id: book_id.clone(),
                            reason,
                        });
                    }
                    LocalDeleteDisposition::None => {
                        counts.books_added_from_source += 1;
                        books_to_add_locally.push(book_id.clone());
                        plan_book_and_cover_copy_if_in_legacy(
                            book_id,
                            bp,
                            None,
                            legacy_inv.as_ref(),
                            &local.disk_book_paths,
                            &local_row_path_counts,
                            &mut occupied_book_paths,
                            &mut planned_asset_copies,
                        );
                        let book_planned_from_legacy = planned_asset_copies.iter().any(|p| {
                            matches!(p, PlannedAssetCopy::BookFromLegacy { book_id: id, .. } if id == book_id)
                        });
                        let cover_planned_from_legacy = planned_asset_copies.iter().any(|p| {
                            matches!(p, PlannedAssetCopy::CoverFromLegacy { book_id: id, .. } if id == book_id)
                        });
                        if let Some(lib_id) = dest_library_id {
                            if !book_planned_from_legacy {
                                if let Ok(digest) = Sha256Digest::parse_canonical(&bp.file_ref.digest) {
                                    let target_rel_path = allocate_distinct_book_rel_path(
                                        book_id,
                                        bp.format,
                                        &occupied_book_paths,
                                        None,
                                    );
                                    occupied_book_paths
                                        .insert(canonical_rel_path_key(&target_rel_path));
                                    planned_asset_copies.push(PlannedAssetCopy::BookFromRemote {
                                        book_id: book_id.clone(),
                                        object_key: ObjectKey::blob(lib_id.clone(), digest),
                                        target_rel_path,
                                        content_ref: bp.file_ref.clone(),
                                        format: bp.format,
                                    });
                                }
                            }
                            if !cover_planned_from_legacy {
                                if let Some(ref cref) = bp.cover_ref {
                                    if let Ok(digest) = Sha256Digest::parse_canonical(&cref.digest) {
                                        planned_asset_copies.push(
                                            PlannedAssetCopy::CoverFromRemote {
                                                book_id: book_id.clone(),
                                                object_key: ObjectKey::blob(lib_id.clone(), digest),
                                                content_ref: cref.clone(),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(local_book) => {
                // Book exists locally AND in candidate_state.
                // Check file asset availability & anchor match.
                if let Some(lf) = local_book.file_asset.content_ref() {
                    if *lf != bp.file_ref || local_book.format != Some(bp.format) {
                        conflicts.push(ConflictItem {
                            conflict_id: format!("book:{book_id}:anchor"),
                            kind: ConflictKind::AnchorMismatch,
                            domain: SyncDomain::Books,
                            entity_id: book_id.clone(),
                            field: Some("file_ref".to_string()),
                            local_summary: format!("{} ({} bytes)", lf.digest, lf.byte_length),
                            remote_or_baseline_summary: format!(
                                "{} ({} bytes)",
                                bp.file_ref.digest, bp.file_ref.byte_length
                            ),
                            requires_decision: true,
                            allowed_choices: vec![],
                        });
                    }
                } else {
                    // Local row exists (e.g., upgraded Mac!) but book bytes are
                    // missing locally -> copy from legacy source or stage/verify from v2!
                    plan_book_and_cover_copy_if_in_legacy(
                        book_id,
                        bp,
                        Some(local_book),
                        legacy_inv.as_ref(),
                        &local.disk_book_paths,
                        &local_row_path_counts,
                        &mut occupied_book_paths,
                        &mut planned_asset_copies,
                    );
                    let book_planned_from_legacy = planned_asset_copies.iter().any(|p| {
                        matches!(p, PlannedAssetCopy::BookFromLegacy { book_id: id, .. } if id == book_id)
                    });
                    if !book_planned_from_legacy {
                        if let Some(lib_id) = dest_library_id {
                            if let Ok(digest) = Sha256Digest::parse_canonical(&bp.file_ref.digest) {
                                let target_rel_path = choose_safe_book_target_path(
                                    book_id,
                                    bp.format,
                                    Some(local_book),
                                    &local.disk_book_paths,
                                    &local_row_path_counts,
                                    &mut occupied_book_paths,
                                );
                                planned_asset_copies.push(PlannedAssetCopy::BookFromRemote {
                                    book_id: book_id.clone(),
                                    object_key: ObjectKey::blob(lib_id.clone(), digest),
                                    target_rel_path,
                                    content_ref: bp.file_ref.clone(),
                                    format: bp.format,
                                });
                            }
                        }
                    }
                }

                // Cover backfill if missing locally and available in legacy or remote.
                let local_cover_ok = local_book
                    .cover_asset
                    .as_ref()
                    .and_then(VerifiedAssetState::content_ref)
                    .zip(bp.cover_ref.as_ref())
                    .is_some_and(|(lc, bc)| lc == bc);
                if !local_cover_ok {
                    plan_cover_copy_if_in_legacy(
                        book_id,
                        bp.cover_ref.as_ref(),
                        legacy_inv.as_ref(),
                        &mut planned_asset_copies,
                    );
                    let cover_planned_from_legacy = planned_asset_copies.iter().any(|p| {
                        matches!(p, PlannedAssetCopy::CoverFromLegacy { book_id: id, .. } if id == book_id)
                    });
                    if !cover_planned_from_legacy {
                        if let (Some(lib_id), Some(ref cref)) = (dest_library_id, &bp.cover_ref) {
                            if let Ok(digest) = Sha256Digest::parse_canonical(&cref.digest) {
                                planned_asset_copies.push(PlannedAssetCopy::CoverFromRemote {
                                    book_id: book_id.clone(),
                                    object_key: ObjectKey::blob(lib_id.clone(), digest),
                                    content_ref: cref.clone(),
                                });
                            }
                        }
                    }
                }

                // Compare mutable fields & reading position!
                classify_overlapping_book(
                    local_book,
                    bp,
                    candidate_projection_before_local
                        .reading_states
                        .get(book_id)
                        .and_then(|r| r.projected.as_ref()),
                    &local,
                    baseline_ref,
                    &pending_index,
                    &dirty_index,
                    allow_keep_both,
                    &mut counts,
                    &mut proven_local_edits,
                    &mut conflicts,
                    &mut blockers,
                )?;
            }
        }
    }

    // Inspect local books NOT alive in candidate_state:
    // - Could be baseline-tombstoned (deleted book on stale device!)
    // - Could be deleted in remote_state (v2 deletion!)
    // - Could be a genuinely local-only book (new offline import!)
    for (book_id, local_book) in &local.library.books {
        if candidate_projection_before_local.books.contains_key(book_id) {
            continue;
        }
        let baseline_tombstone_ts = baseline_ref.and_then(|b| b.tombstone_ts("book", book_id));
        let remote_deleted_rec = candidate_state.books.get(book_id);
        let remote_deleted = remote_deleted_rec.is_some();

        if baseline_tombstone_ts.is_some() || remote_deleted {
            // Check immutable book file anchor & format BEFORE any suppression
            // so incompatible local EPUB/PDF bytes under a deleted book ID are
            // NEVER silently scheduled for deletion!
            let expected_anchor: Option<(ContentRef, BookFormat)> =
                if let Some(rem_rec) = remote_deleted_rec {
                    Some((rem_rec.file_ref.clone(), rem_rec.format))
                } else {
                    baseline_ref
                        .and_then(|b| b.books.get(book_id))
                        .and_then(|bb| {
                            let fmt = match bb.format.as_str() {
                                "epub" => BookFormat::Epub,
                                "pdf" => BookFormat::Pdf,
                                _ => return None,
                            };
                            Some((bb.file_ref.to_content_ref().ok()?, fmt))
                        })
                };
            if let Some((exp_ref, exp_fmt)) = expected_anchor {
                if let Some(lf) = local_book.file_asset.content_ref() {
                    if *lf != exp_ref || local_book.format != Some(exp_fmt) {
                        conflicts.push(ConflictItem {
                            conflict_id: format!("book:{book_id}:anchor"),
                            kind: ConflictKind::AnchorMismatch,
                            domain: SyncDomain::Books,
                            entity_id: book_id.clone(),
                            field: Some("file_ref".to_string()),
                            local_summary: format!("{} ({} bytes)", lf.digest, lf.byte_length),
                            remote_or_baseline_summary: format!(
                                "{} ({} bytes)",
                                exp_ref.digest, exp_ref.byte_length
                            ),
                            requires_decision: true,
                            allowed_choices: vec![],
                        });
                        continue;
                    }
                }
            }

            // Refuse pending `CollectionBookAdd` operations AND unproven local
            // `collection_books` membership rows (e.g. post-M1 links added while
            // capture was inactive) targeting a deleted book BEFORE suppressing
            // or cascading deletion!
            let mut unproven_mems_on_deleted: BTreeSet<String> = pending_index
                .uncovered_membership_adds_for_book(book_id, baseline_ref, baseline_tombstone_ts)
                .into_iter()
                .collect();
            for ((col_id, m_book_id), local_m) in &local.library.memberships {
                if m_book_id != book_id {
                    continue;
                }
                let key = format!("{col_id}:{book_id}");
                let proven_stale = baseline_ref.is_some_and(|b| {
                    let mem_tomb_stale = b
                        .tombstone_ts("collection_book", &key)
                        .is_some_and(|dts| local_m.updated_at <= dts);
                    let in_base_stale = b
                        .collection_memberships
                        .get(col_id)
                        .and_then(|m| m.get(book_id))
                        .is_some_and(|bm| {
                            local_m.updated_at <= bm.legacy_updated_at
                                && baseline_tombstone_ts.is_none_or(|dts| local_m.updated_at <= dts)
                        });
                    mem_tomb_stale || in_base_stale
                });
                if !proven_stale {
                    unproven_mems_on_deleted.insert(col_id.clone());
                }
            }
            if !unproven_mems_on_deleted.is_empty() {
                for col_id in unproven_mems_on_deleted {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection_book".to_string(),
                        entity_id: format!("{col_id}:{book_id}"),
                        reason: "local or pending collection membership references a deleted book and is not proven stale in baseline; preserve local state and resolve before cascading deletion".to_string(),
                    });
                }
                continue;
            }

            let has_unpublished_edit = book_has_unpublished_local_activity(
                book_id,
                local_book,
                &local,
                baseline_ref,
                baseline_tombstone_ts,
                &pending_index,
                &dirty_index,
            );
            if has_unpublished_edit {
                let can_keep_local = local_book.file_asset.content_ref().is_some();
                let mut allowed = vec![ConflictDecisionChoice::KeepRemoteOrBaseline];
                if can_keep_local {
                    allowed.push(ConflictDecisionChoice::KeepLocalAsNewEdit);
                }
                conflicts.push(ConflictItem {
                    conflict_id: format!("book:{book_id}:deleted_vs_local_edit"),
                    kind: ConflictKind::DeletedInBaselineWithLocalEdit,
                    domain: SyncDomain::Books,
                    entity_id: book_id.clone(),
                    field: Some("lifecycle".to_string()),
                    local_summary: format!(
                        "local copy {:?} has unpublished edits or annotations",
                        local_book.title
                    ),
                    remote_or_baseline_summary: "deleted in migrated library".to_string(),
                    requires_decision: true,
                    allowed_choices: allowed,
                });
            } else {
                // Proven stale copy of a deleted book -> suppress without resurrection!
                counts.stale_deleted_books_suppressed += 1;
                suppressed_deleted_book_ids.push(book_id.clone());
            }
        } else {
            // Genuine local-only book addition (absent from baseline & remote).
            if local_book.file_asset.content_ref().is_none() {
                if !request.scenario.is_empty_v2_start() {
                    unresolved.push(UnresolvedItem::MissingBookOriginal {
                        book_id: book_id.clone(),
                    });
                    blockers.push(RecoveryBlocker::UnresolvedBookOriginals {
                        book_ids: vec![book_id.clone()],
                    });
                }
            } else {
                counts.books_added_from_local += 1;
                books_to_upload_from_local.push(book_id.clone());
                proven_local_edits.push(ProvenLocalEditSummary {
                    domain: SyncDomain::Books,
                    entity_id: book_id.clone(),
                    field: None,
                    reason: "local-only book absent from remote/baseline".to_string(),
                });
            }
        }
    }

    // Inspect local highlights, bookmarks, vocab, collections, memberships,
    // chats, and chat_messages for proven unpublished additions/edits/deletions,
    // covered stale rows, anchor mismatches, and ambiguous conflicts!
    classify_local_non_book_entities(
        &local,
        baseline_ref,
        baseline_writer,
        &candidate_state,
        &candidate_projection_before_local,
        &suppressed_deleted_book_ids,
        &pending_index,
        &dirty_index,
        allow_keep_both,
        &mut counts,
        &mut proven_local_edits,
        &mut conflicts,
        &mut blockers,
    )?;

    // Ownership unresolved check (OrphanAnnotation / BrokenCollectionLink).
    let unresolved_ownership_count = unresolved
        .iter()
        .filter(|u| {
            matches!(
                u,
                UnresolvedItem::OrphanAnnotation { .. }
                    | UnresolvedItem::BrokenCollectionLink { .. }
            )
        })
        .count();
    if unresolved_ownership_count > 0 {
        blockers.push(RecoveryBlocker::UnresolvedOwnership {
            count: unresolved_ownership_count,
        });
    }

    // Build an in-memory simulated preview state using the EXACT same merge
    // inputs as `commit_recovery` (including `local.replica_state` when capture
    // is active) so preview and commit never diverge silently!
    let preview_writer = local
        .local_sync_state
        .as_ref()
        .map(|s| s.writer_id)
        .unwrap_or_else(|| WriterId::from_uuid(uuid::Uuid::nil()));
    let preview_counter_start = local
        .local_sync_state
        .as_ref()
        .map(|s| s.counter)
        .unwrap_or(0);
    let mut preview_state = candidate_state.clone();
    if destination_isolation_safe
        && local
            .local_sync_state
            .as_ref()
            .is_some_and(|s| s.capture_state != CaptureState::Inactive)
    {
        if let Err(err) = preview_state.merge_into(&local.replica_state) {
            blockers.push(RecoveryBlocker::IncompatibleRemoteBaseline {
                baseline_id: encoded_baseline
                    .as_ref()
                    .map(|e| e.baseline_id.as_prefixed_str())
                    .unwrap_or_else(|| "local_replica_state".to_string()),
                reason: format!("local causal replica state conflicts with remote: {err}"),
            });
        }
    }
    if blockers.is_empty() && diagnostics.is_empty() {
        apply_classified_local_edits_to_state(
            &mut preview_state,
            &local,
            baseline_ref,
            &suppressed_deleted_book_ids,
            &BTreeMap::new(),
            preview_writer,
            preview_counter_start,
        )?;
    }
    let projected_preview = preview_state.project();

    // Surface any M2 conflicts present in `projected_preview` (divergent
    // reading positions, competing highlight notes, deletion survivals).
    for (book_id, rs) in &projected_preview.reading_states {
        if rs.has_conflict {
            counts.m2_projected_conflicts += 1;
            conflicts.push(ConflictItem {
                conflict_id: format!("m2:reading_state:{book_id}"),
                kind: ConflictKind::ReadingPositionConflict,
                domain: SyncDomain::ReadingStates,
                entity_id: book_id.clone(),
                field: Some("position".to_string()),
                local_summary: format!("{} alternate position(s)", rs.alternates.len()),
                remote_or_baseline_summary: format!("{:?}", rs.projected),
                requires_decision: false,
                allowed_choices: vec![ConflictDecisionChoice::KeepBothAsConflict],
            });
        }
    }
    for (hl_id, hl) in &projected_preview.highlights {
        if hl.has_note_conflict {
            counts.m2_projected_conflicts += 1;
            conflicts.push(ConflictItem {
                conflict_id: format!("m2:highlight_note:{hl_id}"),
                kind: ConflictKind::HighlightNoteConflict,
                domain: SyncDomain::Highlights,
                entity_id: hl_id.clone(),
                field: Some("note".to_string()),
                local_summary: format!("{} note variant(s)", hl.note_variants.len()),
                remote_or_baseline_summary: format!("{:?}", hl.note),
                requires_decision: false,
                allowed_choices: vec![ConflictDecisionChoice::KeepBothAsConflict],
            });
        }
    }
    for (book_id, bp) in &projected_preview.books {
        if bp.survived_deletion.is_some() {
            counts.m2_projected_conflicts += 1;
            conflicts.push(ConflictItem {
                conflict_id: format!("m2:deletion_survival:book:{book_id}"),
                kind: ConflictKind::DeletionSurvival,
                domain: SyncDomain::Books,
                entity_id: book_id.clone(),
                field: Some("lifecycle".to_string()),
                local_summary: "book survived deletion due to concurrent edit".to_string(),
                remote_or_baseline_summary: "active deletion marker present".to_string(),
                requires_decision: false,
                allowed_choices: vec![],
            });
        }
    }

    if !diagnostics.is_empty() {
        blockers.push(RecoveryBlocker::IncompatibleInputs {
            count: diagnostics.len(),
        });
    }
    let anchor_conflict_books: Vec<String> = conflicts
        .iter()
        .filter(|c| c.kind == ConflictKind::AnchorMismatch)
        .map(|c| c.entity_id.clone())
        .collect();
    if !anchor_conflict_books.is_empty() {
        blockers.push(RecoveryBlocker::AnchorConflicts {
            book_ids: anchor_conflict_books,
        });
    }

    counts.proven_local_unpublished_edits = proven_local_edits.len();
    counts.unavailable_originals = unresolved.len();
    counts.conflicts_requiring_decision = conflicts.iter().filter(|c| c.requires_decision).count();
    counts.diagnostics = diagnostics.len();
    counts.subsequent_legacy_writes = subsequent_legacy_writes.len();

    let effective_legacy_fp = legacy_inv
        .as_ref()
        .or(audit_legacy_inv.as_ref())
        .map(|l| &l.source_fingerprint);
    let preview_fingerprint = compute_preview_fingerprint(
        request,
        &local.db_fingerprint,
        &local.files_fingerprint,
        effective_legacy_fp,
        remote_listing_fp.as_ref(),
        encoded_baseline.as_ref().map(|e| &e.baseline_id),
        allow_account_switch_from,
    )?;

    let can_commit = blockers.is_empty()
        && !unresolved.iter().any(|u| {
            matches!(
                u,
                UnresolvedItem::IncompleteSourceListing { .. }
                    | UnresolvedItem::EvictedLegacyMetadata { .. }
                    | UnresolvedItem::UnavailableLegacyMetadata { .. }
                    | UnresolvedItem::MalformedLegacyMetadata { .. }
                    | UnresolvedItem::MalformedLegacyLogLine { .. }
                    | UnresolvedItem::MalformedLegacyEvent { .. }
                    | UnresolvedItem::MalformedPendingEvent { .. }
                    | UnresolvedItem::EvictedBookOriginal { .. }
                    | UnresolvedItem::MissingBookOriginal { .. }
                    | UnresolvedItem::UnavailableBookOriginal { .. }
                    | UnresolvedItem::EvictedCoverOriginal { .. }
                    | UnresolvedItem::UnavailableCoverOriginal { .. }
                    | UnresolvedItem::OrphanAnnotation { .. }
                    | UnresolvedItem::BrokenCollectionLink { .. }
            )
        });

    let local_book_ids: BTreeSet<String> = local.library.books.keys().cloned().collect();
    let mut source_or_remote_book_ids: BTreeSet<String> = remote_state
        .project()
        .books
        .keys()
        .cloned()
        .collect();
    if let Some(ref linv) = legacy_inv {
        source_or_remote_book_ids.extend(linv.library.books.keys().cloned());
    }
    if source_or_remote_book_ids.is_empty() {
        if let Some(ref enc) = encoded_baseline {
            source_or_remote_book_ids.extend(enc.baseline.books.keys().cloned());
        }
    }

    Ok(RecoveryPreview {
        scenario: request.scenario,
        destination: request.destination.clone(),
        protection_mode: request.protection_mode,
        runtime_mode: request.runtime_mode,
        preview_fingerprint,
        local_db_fingerprint: local.db_fingerprint,
        local_files_fingerprint: local.files_fingerprint,
        legacy_source_fingerprint: legacy_inv
            .or(audit_legacy_inv)
            .map(|l| l.source_fingerprint),
        remote_listing_fingerprint: remote_listing_fp,
        counts,
        discovered_sibling_libraries,
        established_or_joined_baseline_id: encoded_baseline.as_ref().map(|e| e.baseline_id.clone()),
        will_publish_new_baseline,
        already_migrated_repeat_join,
        books_to_add_locally,
        books_to_upload_from_local,
        suppressed_deleted_book_ids,
        proven_local_edits,
        unresolved,
        diagnostics,
        conflicts,
        subsequent_legacy_writes,
        blockers,
        can_commit,
        local_book_ids,
        source_or_remote_book_ids,
        projected_preview,
        encoded_baseline,
        planned_asset_copies,
        remote_writer_ids,
        remote_state,
    })
}

fn compute_preview_fingerprint(
    request: &PreviewRequest,
    local_db_fp: &Sha256Digest,
    local_files_fp: &Sha256Digest,
    legacy_fp: Option<&Sha256Digest>,
    remote_fp: Option<&Sha256Digest>,
    baseline_id: Option<&Sha256Digest>,
    allow_account_switch_from: Option<&DestinationKey>,
) -> RecoveryResult<Sha256Digest> {
    let mut hasher = Sha256::new();
    hasher.update(b"quill-recovery-preview-v1:");
    hasher.update(request.scenario.as_str().as_bytes());
    hasher.update(b"|");
    if let Some(ref dest) = request.destination {
        hasher.update(dest.provider.as_bytes());
        hasher.update(b"/");
        hasher.update(dest.account_id.as_bytes());
        hasher.update(b"/");
        hasher.update(dest.library_id.as_str().as_bytes());
    }
    hasher.update(b"|");
    if let Some(ref obs) = request.observed_account_id {
        hasher.update(obs.as_bytes());
    }
    hasher.update(b"|");
    hasher.update(request.protection_mode.as_str().as_bytes());
    hasher.update(b"|");
    if let Some(prev) = allow_account_switch_from {
        hasher.update(b"SWITCH:");
        hasher.update(prev.provider.as_bytes());
        hasher.update(b"/");
        hasher.update(prev.account_id.as_bytes());
        hasher.update(b"/");
        hasher.update(prev.library_id.as_str().as_bytes());
        hasher.update(b"|");
    }
    hasher.update(local_db_fp.as_bytes());
    hasher.update(local_files_fp.as_bytes());
    if let Some(l) = legacy_fp {
        hasher.update(b"L");
        hasher.update(l.as_bytes());
    }
    if let Some(r) = remote_fp {
        hasher.update(b"R");
        hasher.update(r.as_bytes());
    }
    if let Some(b) = baseline_id {
        hasher.update(b"B");
        hasher.update(b.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Sha256Digest::parse_canonical(&format!("sha256:{hex}"))?)
}

// -----------------------------------------------------------------------------
// Pending outbox & dirty revision indices
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingLegacyStatus {
    /// No pending legacy event applies, OR every matching pending event is
    /// already covered by `baseline.observed_legacy_states` (stale replay left
    /// in `_pending_publish` after retired `replay.rs` appended the log before
    /// deleting pending rows).
    NoneOrCoveredByBaseline,
    /// Proven unpublished legacy edit whose timestamp is strictly newer than
    /// the baseline entity and whose payload matches the current local row.
    ProvenUnsent,
    /// Unobserved pending event whose timestamp is not strictly newer than the
    /// baseline entity or whose payload disagrees with the current local row.
    AmbiguousOrStale,
}

#[derive(Debug, Default)]
struct PendingEventIndex {
    events: Vec<LocalPendingEvent>,
    highlight_adds: BTreeSet<String>,
    highlight_colors: BTreeSet<String>,
    highlight_notes: BTreeSet<String>,
    bookmark_adds: BTreeSet<String>,
    vocab_adds: BTreeSet<String>,
    vocab_mastery: BTreeSet<String>,
    collection_creates: BTreeSet<String>,
    collection_renames: BTreeSet<String>,
    collection_reorders: BTreeSet<String>,
    chat_creates: BTreeSet<String>,
    chat_renames: BTreeSet<String>,
    chat_message_adds: BTreeSet<String>,
}

fn legacy_meta_value_to_str(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Null => Some(String::new()),
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn is_observed_for_local_or_stamp(
    baseline: &MigrationBaseline,
    entity: &str,
    id: &str,
    field: &str,
    value: &str,
    ts: i64,
    row_device: &str,
    local_hash: Option<&str>,
) -> bool {
    baseline.is_observed_legacy_state(entity, id, field, value, ts, PRE_SYNC_DEVICE_SENTINEL, local_hash)
        || baseline.is_observed_legacy_state(entity, id, field, value, ts, row_device, local_hash)
}

impl PendingEventIndex {
    fn classify_book_reading_edit(
        &self,
        book_id: &str,
        local_book: &MaterializedBook,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<&LocalPendingEvent> = Vec::new();
        for ev in &self.events {
            match &ev.body {
                LegacyEventBody::BookProgressSet {
                    book,
                    progress,
                    cfi,
                } if book == book_id => {
                    let covered = baseline.is_some_and(|b| {
                        let mut cands = vec![canonical_reading_position_value(
                            "reading",
                            *progress,
                            cfi.as_deref(),
                        )];
                        if *progress == 0 {
                            cands.push(canonical_reading_position_value("unread", 0, cfi.as_deref()));
                        }
                        if *progress == 100 {
                            cands.push(canonical_reading_position_value(
                                "finished",
                                100,
                                cfi.as_deref(),
                            ));
                        }
                        cands.push(canonical_reading_position_value(
                            &local_book.status_raw,
                            *progress,
                            cfi.as_deref(),
                        ));
                        cands.iter().any(|canon| {
                            is_observed_for_local_or_stamp(
                                b,
                                "book",
                                book_id,
                                "reading_state",
                                canon,
                                ev.ts,
                                &local_book.updated_by_device,
                                local_hash,
                            )
                        })
                    });
                    if !covered {
                        uncovered.push(ev);
                    }
                }
                LegacyEventBody::BookStatusSet { book, status } if book == book_id => {
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "book",
                            book_id,
                            "status",
                            status,
                            ev.ts,
                            &local_book.updated_by_device,
                            local_hash,
                        ) || is_observed_for_local_or_stamp(
                            b,
                            "book",
                            book_id,
                            "reading_state",
                            &canonical_reading_position_value(
                                status,
                                local_book.progress,
                                local_book.current_cfi.as_deref(),
                            ),
                            ev.ts,
                            &local_book.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push(ev);
                    }
                }
                _ => {}
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }

        // Independently verify BOTH `(status)` and `(progress, current_cfi)`
        // coordinates! A `BookStatusSet` event alone NEVER proves a differing
        // `(progress, current_cfi)`, and a `BookProgressSet` event alone NEVER
        // proves an unrelated `status` change.
        let latest_progress_ev = uncovered
            .iter()
            .copied()
            .filter(|ev| matches!(ev.body, LegacyEventBody::BookProgressSet { .. }))
            .max_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)));
        let latest_status_ev = uncovered
            .iter()
            .copied()
            .filter(|ev| matches!(ev.body, LegacyEventBody::BookStatusSet { .. }))
            .max_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)));

        let Some(base) = baseline else {
            return PendingLegacyStatus::AmbiguousOrStale;
        };
        let base_book = base.books.get(book_id);
        let base_ts = base_book.map(|bb| bb.legacy_updated_at);
        let base_pos = base_book.and_then(|bb| bb.reading_position.to_position().ok());
        let Ok(local_pos) = local_book.normalized_reading_position() else {
            return PendingLegacyStatus::AmbiguousOrStale;
        };

        let progress_or_cfi_differs = base_pos.as_ref().is_none_or(|bp| {
            bp.progress != local_pos.progress || bp.locator != local_pos.locator
        });
        let status_differs = base_pos
            .as_ref()
            .is_none_or(|bp| bp.status != local_pos.status);

        let progress_ev_ok = latest_progress_ev.is_some_and(|ev| {
            base_ts.is_none_or(|bts| ev.ts > bts)
                && matches!(
                    &ev.body,
                    LegacyEventBody::BookProgressSet { progress, cfi, .. }
                        if *progress == local_book.progress
                            && cfi.as_deref() == local_book.current_cfi.as_deref()
                )
        });
        let status_ev_ok = latest_status_ev.is_some_and(|ev| {
            base_ts.is_none_or(|bts| ev.ts > bts)
                && matches!(
                    &ev.body,
                    LegacyEventBody::BookStatusSet { status, .. }
                        if status == &local_book.status_raw
                )
        });

        // If any uncovered pending event exists for a coordinate, it must match
        // the current local row and be strictly newer than baseline; AND any
        // coordinate differing from baseline must be proven by its own event!
        if latest_progress_ev.is_some() && !progress_ev_ok {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        if latest_status_ev.is_some() && !status_ev_ok {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        if progress_or_cfi_differs && !progress_ev_ok {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        if status_differs && !status_ev_ok {
            return PendingLegacyStatus::AmbiguousOrStale;
        }

        if progress_ev_ok || status_ev_ok {
            PendingLegacyStatus::ProvenUnsent
        } else {
            PendingLegacyStatus::AmbiguousOrStale
        }
    }

    fn classify_book_meta_edit(
        &self,
        book_id: &str,
        field: &str,
        local_val: &str,
        local_book: &MaterializedBook,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, Option<String>)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::BookMetadataSet {
                book,
                field: ev_field,
                value,
            } = &ev.body
            {
                if book == book_id && ev_field == field {
                    let val_str = legacy_meta_value_to_str(value);
                    let covered = val_str.as_deref().is_some_and(|vs| {
                        baseline.is_some_and(|b| {
                            is_observed_for_local_or_stamp(
                                b,
                                "book",
                                book_id,
                                field,
                                vs,
                                ev.ts,
                                &local_book.updated_by_device,
                                local_hash,
                            )
                        })
                    });
                    if !covered {
                        uncovered.push((ev, val_str));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, last_val) = uncovered
            .iter()
            .max_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if last_val.as_deref() != Some(local_val) {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.books.get(book_id))
            .map(|bb| bb.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn classify_highlight_note_edit(
        &self,
        hl_id: &str,
        hl: &MaterializedHighlight,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, Option<&str>)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::HighlightNoteSet { id, note } = &ev.body {
                if id == hl_id {
                    let val_str = note.as_deref().unwrap_or("");
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "highlight",
                            hl_id,
                            "note",
                            val_str,
                            ev.ts,
                            &hl.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push((ev, note.as_deref()));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, last_note) = uncovered
            .iter()
            .max_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if *last_note != hl.note.as_deref() {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.highlights.get(hl_id))
            .map(|bh| bh.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn classify_highlight_color_edit(
        &self,
        hl_id: &str,
        hl: &MaterializedHighlight,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, &str)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::HighlightColorSet { id, color } = &ev.body {
                if id == hl_id {
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "highlight",
                            hl_id,
                            "color",
                            color,
                            ev.ts,
                            &hl.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push((ev, color.as_str()));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, last_color) = uncovered
            .iter()
            .max_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if *last_color != hl.color.as_str() {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.highlights.get(hl_id))
            .map(|bh| bh.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn classify_vocab_schedule_edit(
        &self,
        v_id: &str,
        v: &MaterializedVocab,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, &str, Option<i64>, i64)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::VocabMasterySet {
                id,
                mastery,
                next_review_at,
                review_count,
            } = &ev.body
            {
                if id == v_id {
                    let canon =
                        canonical_vocab_schedule_value(mastery, *next_review_at, *review_count);
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "vocab",
                            v_id,
                            "schedule",
                            &canon,
                            ev.ts,
                            &v.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push((ev, mastery.as_str(), *next_review_at, *review_count));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, mastery, next_review_at, review_count) = uncovered
            .iter()
            .max_by(|(a, _, _, _), (b, _, _, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if *mastery != v.mastery.as_str()
            || *next_review_at != v.next_review_at
            || *review_count != v.review_count
        {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.vocab_words.get(v_id))
            .map(|bv| bv.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn classify_collection_rename(
        &self,
        col_id: &str,
        col: &MaterializedCollection,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, &str)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::CollectionRename { id, name } = &ev.body {
                if id == col_id {
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "collection",
                            col_id,
                            "name",
                            name,
                            ev.ts,
                            &col.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push((ev, name.as_str()));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, last_name) = uncovered
            .iter()
            .max_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if *last_name != col.name.as_str() {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.collections.get(col_id))
            .map(|bc| bc.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn classify_collection_reorder(
        &self,
        col_id: &str,
        col: &MaterializedCollection,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, i32)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::CollectionReorder { id, sort_order } = &ev.body {
                if id == col_id {
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "collection",
                            col_id,
                            "sort_order",
                            &sort_order.to_string(),
                            ev.ts,
                            &col.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push((ev, *sort_order));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, last_order) = uncovered
            .iter()
            .max_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if *last_order != col.sort_order {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.collections.get(col_id))
            .map(|bc| bc.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn classify_chat_rename(
        &self,
        chat_id: &str,
        ch: &MaterializedChat,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
    ) -> PendingLegacyStatus {
        let local_hash = local.local_device_id_hash.as_deref();
        let mut uncovered: Vec<(&LocalPendingEvent, &str)> = Vec::new();
        for ev in &self.events {
            if let LegacyEventBody::ChatRename { id, title } = &ev.body {
                if id == chat_id {
                    let covered = baseline.is_some_and(|b| {
                        is_observed_for_local_or_stamp(
                            b,
                            "chat",
                            chat_id,
                            "title",
                            title,
                            ev.ts,
                            &ch.updated_by_device,
                            local_hash,
                        )
                    });
                    if !covered {
                        uncovered.push((ev, title.as_str()));
                    }
                }
            }
        }
        if uncovered.is_empty() {
            return PendingLegacyStatus::NoneOrCoveredByBaseline;
        }
        let (last, last_title) = uncovered
            .iter()
            .max_by(|(a, _), (b, _)| a.ts.cmp(&b.ts).then_with(|| a.outbox_id.cmp(&b.outbox_id)))
            .expect("non-empty uncovered");
        if *last_title != ch.title.as_str() {
            return PendingLegacyStatus::AmbiguousOrStale;
        }
        let base_ts = baseline
            .and_then(|b| b.chats.get(chat_id))
            .map(|bc| bc.legacy_updated_at);
        match (baseline, base_ts) {
            (Some(_), Some(bts)) if last.ts > bts => PendingLegacyStatus::ProvenUnsent,
            (Some(_), None) => PendingLegacyStatus::ProvenUnsent,
            _ => PendingLegacyStatus::AmbiguousOrStale,
        }
    }

    fn pending_delete_max_ts(&self, entity_tag: &str, id: &str) -> Option<i64> {
        self.events
            .iter()
            .filter_map(|ev| {
                let matches = match (entity_tag, &ev.body) {
                    ("book", LegacyEventBody::BookDelete { id: eid }) => eid == id,
                    ("highlight", LegacyEventBody::HighlightDelete { id: eid }) => eid == id,
                    ("bookmark", LegacyEventBody::BookmarkDelete { id: eid }) => eid == id,
                    ("vocab", LegacyEventBody::VocabDelete { id: eid }) => eid == id,
                    ("collection", LegacyEventBody::CollectionDelete { id: eid }) => eid == id,
                    (
                        "collection_book",
                        LegacyEventBody::CollectionBookRemove { collection, book },
                    ) => id
                        .split_once(':')
                        .is_some_and(|(c, b)| collection == c && book == b),
                    ("chat", LegacyEventBody::ChatDelete { id: eid }) => eid == id,
                    _ => false,
                };
                matches.then_some(ev.ts)
            })
            .max()
    }

    fn pending_membership_add_max_ts(&self, col_id: &str, book_id: &str) -> Option<i64> {
        self.events
            .iter()
            .filter_map(|ev| match &ev.body {
                LegacyEventBody::CollectionBookAdd { collection, book }
                    if collection == col_id && book == book_id =>
                {
                    Some(ev.ts)
                }
                _ => None,
            })
            .max()
    }

    fn has_uncovered_book_pending(
        &self,
        book_id: &str,
        local_book: &MaterializedBook,
        local: &LocalInventory,
        baseline: Option<&MigrationBaseline>,
        del_ts: Option<i64>,
    ) -> bool {
        let local_hash = local.local_device_id_hash.as_deref();
        for ev in &self.events {
            let targets_book = match &ev.body {
                LegacyEventBody::BookImport(p) => p.id == book_id,
                LegacyEventBody::BookProgressSet { book, .. }
                | LegacyEventBody::BookStatusSet { book, .. }
                | LegacyEventBody::BookMetadataSet { book, .. } => book == book_id,
                _ => false,
            };
            if !targets_book {
                continue;
            }
            if del_ts.is_some_and(|dts| ev.ts > dts) {
                return true;
            }
            let covered = baseline.is_some_and(|b| {
                is_observed_for_local_or_stamp(
                    b,
                    "book",
                    book_id,
                    "exists",
                    "",
                    ev.ts,
                    &local_book.updated_by_device,
                    local_hash,
                )
            });
            if !covered {
                return true;
            }
        }
        false
    }

    fn uncovered_membership_adds_for_book(
        &self,
        book_id: &str,
        baseline: Option<&MigrationBaseline>,
        book_tombstone_ts: Option<i64>,
    ) -> Vec<String> {
        let mut cols = BTreeSet::new();
        for ev in &self.events {
            if let LegacyEventBody::CollectionBookAdd { collection, book } = &ev.body {
                if book != book_id {
                    continue;
                }
                let key = format!("{collection}:{book}");
                let mem_tomb_ts = baseline.and_then(|b| b.tombstone_ts("collection_book", &key));
                let covered_by_tombstone = mem_tomb_ts.is_some_and(|dts| ev.ts <= dts)
                    || book_tombstone_ts.is_some_and(|dts| ev.ts <= dts);
                if !covered_by_tombstone {
                    cols.insert(collection.clone());
                }
            }
        }
        cols.into_iter().collect()
    }
}

fn index_pending_events(events: &[LocalPendingEvent]) -> PendingEventIndex {
    let mut idx = PendingEventIndex {
        events: events.to_vec(),
        ..Default::default()
    };
    for ev in events {
        match &ev.body {
            LegacyEventBody::HighlightAdd(p) => {
                idx.highlight_adds.insert(p.id.clone());
            }
            LegacyEventBody::HighlightColorSet { id, .. } => {
                idx.highlight_colors.insert(id.clone());
            }
            LegacyEventBody::HighlightNoteSet { id, .. } => {
                idx.highlight_notes.insert(id.clone());
            }
            LegacyEventBody::BookmarkAdd(p) => {
                idx.bookmark_adds.insert(p.id.clone());
            }
            LegacyEventBody::VocabAdd(p) => {
                idx.vocab_adds.insert(p.id.clone());
            }
            LegacyEventBody::VocabMasterySet { id, .. } => {
                idx.vocab_mastery.insert(id.clone());
            }
            LegacyEventBody::CollectionCreate { id, .. } => {
                idx.collection_creates.insert(id.clone());
            }
            LegacyEventBody::CollectionRename { id, .. } => {
                idx.collection_renames.insert(id.clone());
            }
            LegacyEventBody::CollectionReorder { id, .. } => {
                idx.collection_reorders.insert(id.clone());
            }
            LegacyEventBody::ChatCreate { id, .. } => {
                idx.chat_creates.insert(id.clone());
            }
            LegacyEventBody::ChatRename { id, .. } => {
                idx.chat_renames.insert(id.clone());
            }
            LegacyEventBody::ChatMessageAdd(p) => {
                idx.chat_message_adds.insert(p.id.clone());
            }
            LegacyEventBody::BookImport(_)
            | LegacyEventBody::BookDelete { .. }
            | LegacyEventBody::BookProgressSet { .. }
            | LegacyEventBody::BookStatusSet { .. }
            | LegacyEventBody::BookMetadataSet { .. }
            | LegacyEventBody::HighlightDelete { .. }
            | LegacyEventBody::BookmarkDelete { .. }
            | LegacyEventBody::VocabDelete { .. }
            | LegacyEventBody::TranslationAdd(_)
            | LegacyEventBody::TranslationDelete { .. }
            | LegacyEventBody::CollectionDelete { .. }
            | LegacyEventBody::CollectionBookAdd { .. }
            | LegacyEventBody::CollectionBookRemove { .. }
            | LegacyEventBody::ChatDelete { .. } => {}
        }
    }
    idx
}

type DirtyIndex = BTreeSet<(SyncDomain, String, String, String)>;

fn index_dirty_revisions(dirty: &[crate::sync::capture::DirtyRevision]) -> DirtyIndex {
    dirty
        .iter()
        .map(|d| {
            (
                d.domain,
                d.entity_id.clone(),
                d.secondary_id.clone(),
                d.field.clone(),
            )
        })
        .collect()
}

fn baseline_max_legacy_ts(baseline: &MigrationBaseline) -> Option<i64> {
    let mut max_ts: Option<i64> = None;
    for cov in baseline.source_coverage.values() {
        for ts in [cov.max_event_ts, cov.snapshot_generated_at]
            .into_iter()
            .flatten()
        {
            max_ts = Some(max_ts.map_or(ts, |prev| prev.max(ts)));
        }
    }
    max_ts
}

const MAX_RECOVERY_REVIEW_DELTA: u64 = 100_000;

fn paths_alias_or_nest(a: &std::path::Path, b: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| -> std::path::PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    };
    let ca = norm(a);
    let cb = norm(b);
    ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca)
}

fn is_local_device_or_post_m1_stamp(local: &LocalInventory, updated_by_device: &str) -> bool {
    updated_by_device == PRE_SYNC_DEVICE_SENTINEL
        || local
            .local_device_uuid
            .as_deref()
            .is_some_and(|u| u == updated_by_device)
}

/// True ONLY when this local device itself authored the baseline row (so a
/// post-M1 row-level `updated_at` bump on this device cannot accidentally
/// re-author a stale field over another device's baseline edit).
fn is_same_device_post_m1_owner(
    local: &LocalInventory,
    baseline: Option<&MigrationBaseline>,
    base_author_hash: Option<&str>,
) -> bool {
    match (base_author_hash, local.local_device_id_hash.as_deref()) {
        (Some(bh), Some(lh)) => bh == lh,
        (None, Some(lh)) => baseline.is_some_and(|b| {
            b.source_coverage.len() == 1 && b.source_coverage.contains_key(lh)
        }),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalDeleteDisposition {
    None,
    ProvenSafeToApply,
    Unverifiable(String),
}

fn reg_has_non_baseline_author<T: Clone + Eq>(
    reg: &FieldRegister<T>,
    baseline_writer: Option<WriterId>,
) -> bool {
    reg.candidates()
        .iter()
        .any(|c| Some(c.author.writer) != baseline_writer)
}

fn book_or_children_have_non_baseline_v2_authors(
    state: &ReplicaState,
    book_id: &str,
    baseline_writer: Option<WriterId>,
) -> bool {
    if let Some(b) = state.books.get(book_id) {
        if reg_has_non_baseline_author(&b.lifecycle, baseline_writer)
            || reg_has_non_baseline_author(&b.title, baseline_writer)
            || reg_has_non_baseline_author(&b.author, baseline_writer)
            || reg_has_non_baseline_author(&b.description, baseline_writer)
            || reg_has_non_baseline_author(&b.genre, baseline_writer)
        {
            return true;
        }
    }
    if let Some(rs) = state.reading_states.get(book_id) {
        if reg_has_non_baseline_author(&rs.position, baseline_writer) {
            return true;
        }
    }
    for hl in state.highlights.values().filter(|h| h.book_id == book_id) {
        if reg_has_non_baseline_author(&hl.lifecycle, baseline_writer)
            || reg_has_non_baseline_author(&hl.color, baseline_writer)
            || reg_has_non_baseline_author(&hl.note, baseline_writer)
        {
            return true;
        }
    }
    for bm in state.bookmarks.values().filter(|b| b.book_id == book_id) {
        if reg_has_non_baseline_author(&bm.lifecycle, baseline_writer)
            || reg_has_non_baseline_author(&bm.label, baseline_writer)
        {
            return true;
        }
    }
    for v in state.vocab_words.values().filter(|v| v.book_id == book_id) {
        if reg_has_non_baseline_author(&v.lifecycle, baseline_writer)
            || reg_has_non_baseline_author(&v.schedule, baseline_writer)
            || v.reviews
                .writer_increments
                .keys()
                .any(|w| Some(*w) != baseline_writer)
        {
            return true;
        }
    }
    for ch in state.chats.values().filter(|c| c.book_id == book_id) {
        if reg_has_non_baseline_author(&ch.lifecycle, baseline_writer)
            || reg_has_non_baseline_author(&ch.title, baseline_writer)
            || reg_has_non_baseline_author(&ch.pinned, baseline_writer)
        {
            return true;
        }
        for msg in state
            .chat_messages
            .values()
            .filter(|m| m.chat_id == ch.id)
        {
            if reg_has_non_baseline_author(&msg.lifecycle, baseline_writer) {
                return true;
            }
        }
    }
    for map in state.collection_memberships.values() {
        if let Some(m) = map.get(book_id) {
            if reg_has_non_baseline_author(&m.state, baseline_writer) {
                return true;
            }
        }
    }
    false
}

fn entity_has_non_baseline_v2_authors(
    state: &ReplicaState,
    baseline_writer: Option<WriterId>,
    entity_tag: &str,
    id: &str,
) -> bool {
    match entity_tag {
        "book" => book_or_children_have_non_baseline_v2_authors(state, id, baseline_writer),
        "highlight" => state.highlights.get(id).is_some_and(|h| {
            reg_has_non_baseline_author(&h.lifecycle, baseline_writer)
                || reg_has_non_baseline_author(&h.color, baseline_writer)
                || reg_has_non_baseline_author(&h.note, baseline_writer)
        }),
        "bookmark" => state.bookmarks.get(id).is_some_and(|b| {
            reg_has_non_baseline_author(&b.lifecycle, baseline_writer)
                || reg_has_non_baseline_author(&b.label, baseline_writer)
        }),
        "vocab" => state.vocab_words.get(id).is_some_and(|v| {
            reg_has_non_baseline_author(&v.lifecycle, baseline_writer)
                || reg_has_non_baseline_author(&v.schedule, baseline_writer)
                || v.reviews
                    .writer_increments
                    .keys()
                    .any(|w| Some(*w) != baseline_writer)
        }),
        "collection" => state.collections.get(id).is_some_and(|c| {
            reg_has_non_baseline_author(&c.lifecycle, baseline_writer)
                || reg_has_non_baseline_author(&c.name, baseline_writer)
                || reg_has_non_baseline_author(&c.sort_order, baseline_writer)
        }) || state.collection_memberships.get(id).is_some_and(|m| {
            m.values()
                .any(|mrec| reg_has_non_baseline_author(&mrec.state, baseline_writer))
        }),
        "collection_book" => id.split_once(':').is_some_and(|(col, book)| {
            state
                .collection_memberships
                .get(col)
                .and_then(|m| m.get(book))
                .is_some_and(|m| reg_has_non_baseline_author(&m.state, baseline_writer))
        }),
        "chat" => state.chats.get(id).is_some_and(|c| {
            reg_has_non_baseline_author(&c.lifecycle, baseline_writer)
                || reg_has_non_baseline_author(&c.title, baseline_writer)
                || reg_has_non_baseline_author(&c.pinned, baseline_writer)
                || state
                    .chat_messages
                    .values()
                    .filter(|m| m.chat_id == id)
                    .any(|m| reg_has_non_baseline_author(&m.lifecycle, baseline_writer))
        }),
        _ => false,
    }
}

fn baseline_entity_legacy_updated_at(
    baseline: &MigrationBaseline,
    entity_tag: &str,
    id: &str,
) -> Option<i64> {
    match entity_tag {
        "book" => baseline.books.get(id).map(|b| b.legacy_updated_at),
        "highlight" => baseline.highlights.get(id).map(|h| h.legacy_updated_at),
        "bookmark" => baseline.bookmarks.get(id).map(|b| b.legacy_updated_at),
        "vocab" => baseline.vocab_words.get(id).map(|v| v.legacy_updated_at),
        "collection" => baseline.collections.get(id).map(|c| c.legacy_updated_at),
        "collection_book" => id.split_once(':').and_then(|(col, book)| {
            baseline
                .collection_memberships
                .get(col)
                .and_then(|m| m.get(book))
                .map(|e| e.legacy_updated_at)
        }),
        "chat" => baseline.chats.get(id).map(|c| c.legacy_updated_at),
        _ => None,
    }
}

fn classify_local_delete(
    local: &LocalInventory,
    pending: &PendingEventIndex,
    baseline: Option<&MigrationBaseline>,
    candidate_state: &ReplicaState,
    baseline_writer: Option<WriterId>,
    entity_tag: &str,
    id: &str,
) -> LocalDeleteDisposition {
    // Once this device already has active v2 capture, NEVER replay pre-migration
    // legacy `_pending_publish` or `_tombstones`!
    if local
        .local_sync_state
        .as_ref()
        .is_some_and(|s| s.capture_state != CaptureState::Inactive)
    {
        return LocalDeleteDisposition::None;
    }

    let pending_del_ts = pending.pending_delete_max_ts(entity_tag, id);
    let local_tombstone_ts = local
        .library
        .tombstones
        .get(entity_tag)
        .and_then(|m| m.get(id))
        .copied();
    let baseline_tomb_ts = baseline.and_then(|b| b.tombstone_ts(entity_tag, id));

    // Ignore pending deletes / tombstones already covered by an equal-or-newer
    // baseline tombstone.
    let active_pending_del_ts =
        pending_del_ts.filter(|ts| baseline_tomb_ts.is_none_or(|dts| *ts > dts));
    let active_tomb_ts =
        local_tombstone_ts.filter(|ts| baseline_tomb_ts.is_none_or(|dts| *ts > dts));

    if active_pending_del_ts.is_none() && active_tomb_ts.is_none() {
        return LocalDeleteDisposition::None;
    }

    // Bounded refusal: if a non-baseline v2 writer has ALREADY modified,
    // restored, or added children/memberships under this entity, refuse to
    // blindly cascade or supersede unseen v2 changes!
    if entity_has_non_baseline_v2_authors(candidate_state, baseline_writer, entity_tag, id) {
        return LocalDeleteDisposition::Unverifiable(format!(
            "legacy pending/tombstone deletion of {entity_tag} {id:?} conflicts with newer v2 remote edits or children; preserve both and resolve before retrying"
        ));
    }

    // Require BOTH pending deletes and local tombstones to be strictly newer
    // than the baseline legacy horizon AND the baseline entity's own
    // `legacy_updated_at` before applying against a live baseline/remote entity!
    let Some(b) = baseline else {
        return LocalDeleteDisposition::Unverifiable(format!(
            "legacy deletion for {entity_tag} {id:?} has no verifiable legacy baseline coverage"
        ));
    };
    let max_ts = baseline_max_legacy_ts(b);
    let entity_base_ts = baseline_entity_legacy_updated_at(b, entity_tag, id);

    if let Some(del_ts) = active_pending_del_ts {
        if entity_base_ts.is_some_and(|bts| del_ts <= bts)
            || max_ts.is_none_or(|m| del_ts <= m)
        {
            return LocalDeleteDisposition::Unverifiable(format!(
                "stale legacy pending delete for {entity_tag} {id:?} (ts={del_ts}) is not strictly newer than baseline legacy horizon ({max_ts:?}) or entity stamp ({entity_base_ts:?}); refusing to silently apply"
            ));
        }
        return LocalDeleteDisposition::ProvenSafeToApply;
    }

    if let Some(local_ts) = active_tomb_ts {
        if entity_base_ts.is_none_or(|bts| local_ts > bts)
            && max_ts.is_some_and(|m| local_ts > m)
        {
            return LocalDeleteDisposition::ProvenSafeToApply;
        }
        return LocalDeleteDisposition::Unverifiable(format!(
            "unobserved local tombstone for {entity_tag} {id:?} (ts={local_ts}) is not strictly newer than baseline legacy horizon ({max_ts:?}); refusing to silently drop or apply"
        ));
    }

    LocalDeleteDisposition::None
}

fn is_proven_local_delete(
    local: &LocalInventory,
    pending: &PendingEventIndex,
    baseline: Option<&MigrationBaseline>,
    candidate_state: &ReplicaState,
    baseline_writer: Option<WriterId>,
    entity_tag: &str,
    id: &str,
) -> bool {
    matches!(
        classify_local_delete(
            local,
            pending,
            baseline,
            candidate_state,
            baseline_writer,
            entity_tag,
            id,
        ),
        LocalDeleteDisposition::ProvenSafeToApply
    )
}

fn book_has_unpublished_local_activity(
    book_id: &str,
    local_book: &MaterializedBook,
    local: &LocalInventory,
    baseline: Option<&MigrationBaseline>,
    tombstone_ts: Option<i64>,
    pending: &PendingEventIndex,
    dirty: &DirtyIndex,
) -> bool {
    if pending.has_uncovered_book_pending(book_id, local_book, local, baseline, tombstone_ts)
        || dirty
            .iter()
            .any(|(d, eid, _, _)| matches!(d, SyncDomain::Books | SyncDomain::ReadingStates) && eid == book_id)
    {
        return true;
    }
    let Some(b) = baseline else {
        // Remote v2 deletion without a legacy baseline: require explicit decision!
        return true;
    };
    let local_hash = local.local_device_id_hash.as_deref();
    let local_pos_canon = canonical_reading_position_value(
        &local_book.status_raw,
        local_book.progress,
        local_book.current_cfi.as_deref(),
    );

    if let Some(del_ts) = tombstone_ts {
        if local_book.updated_at > del_ts
            && is_local_device_or_post_m1_stamp(local, &local_book.updated_by_device)
        {
            return true;
        }
        let observed_exists = b.is_observed_legacy_state(
            "book",
            book_id,
            "exists",
            "",
            local_book.updated_at,
            &local_book.updated_by_device,
            local_hash,
        );
        if !observed_exists {
            return true;
        }
    } else {
        // Book was ALIVE in the legacy baseline and deleted later in M2/v2!
        // Require explicit provenance proof for the actual local book row
        // (timestamp + reading position + title/author/description/genre)
        // before suppressing!
        let Some(base_book) = b.books.get(book_id) else {
            return true;
        };
        if local_book.updated_at > base_book.legacy_updated_at {
            return true;
        }
        let local_pos_ok = local_book
            .normalized_reading_position()
            .ok()
            .zip(base_book.reading_position.to_position().ok())
            .is_some_and(|(lp, bp)| lp == bp)
            || b.is_observed_legacy_state(
                "book",
                book_id,
                "reading_state",
                &local_pos_canon,
                local_book.updated_at,
                &local_book.updated_by_device,
                local_hash,
            );
        if !local_pos_ok {
            return true;
        }
        let field_proven = |field: &str, local_val: &str, base_val: &str| -> bool {
            local_val == base_val
                || b.is_observed_legacy_state(
                    "book",
                    book_id,
                    field,
                    local_val,
                    local_book.updated_at,
                    &local_book.updated_by_device,
                    local_hash,
                )
        };
        if !field_proven("title", &local_book.title, &base_book.title)
            || !field_proven("author", &local_book.author, &base_book.author)
            || !field_proven(
                "description",
                local_book.description.as_deref().unwrap_or(""),
                base_book.description.as_deref().unwrap_or(""),
            )
            || !field_proven(
                "genre",
                local_book.genre.as_deref().unwrap_or(""),
                base_book.genre.as_deref().unwrap_or(""),
            )
        {
            return true;
        }
    }

    // Check EVERY child attached to this book (highlights, bookmarks, vocab,
    // chats, and chat messages): NEVER suppress any child that is NOT proven
    // observed in the legacy baseline!
    let base = b;

    for (hl_id, hl) in &local.library.highlights {
        if hl.book_id != book_id {
            continue;
        }
        let observed = base.is_observed_legacy_state(
            "highlight",
            hl_id,
            "exists",
            "",
            hl.updated_at,
            &hl.updated_by_device,
            local_hash,
        ) && base.is_observed_legacy_state(
            "highlight",
            hl_id,
            "note",
            hl.note.as_deref().unwrap_or(""),
            hl.updated_at,
            &hl.updated_by_device,
            local_hash,
        ) && base.is_observed_legacy_state(
            "highlight",
            hl_id,
            "color",
            &hl.color,
            hl.updated_at,
            &hl.updated_by_device,
            local_hash,
        );
        if !observed
            || pending.highlight_adds.contains(hl_id)
            || pending.highlight_notes.contains(hl_id)
            || pending.highlight_colors.contains(hl_id)
            || dirty
                .iter()
                .any(|(d, eid, _, _)| *d == SyncDomain::Highlights && eid == hl_id)
            || tombstone_ts.is_some_and(|dts| {
                hl.updated_at > dts
                    && is_local_device_or_post_m1_stamp(local, &hl.updated_by_device)
            })
        {
            return true;
        }
    }
    for (bm_id, bm) in &local.library.bookmarks {
        if bm.book_id != book_id {
            continue;
        }
        let observed = base.is_observed_legacy_state(
            "bookmark",
            bm_id,
            "exists",
            "",
            bm.updated_at,
            PRE_SYNC_DEVICE_SENTINEL,
            local_hash,
        );
        if !observed
            || pending.bookmark_adds.contains(bm_id)
            || dirty
                .iter()
                .any(|(d, eid, _, _)| *d == SyncDomain::Bookmarks && eid == bm_id)
            || tombstone_ts.is_some_and(|dts| bm.created_at > dts || bm.updated_at > dts)
        {
            return true;
        }
    }
    for (v_id, v) in &local.library.vocab_words {
        if v.book_id != book_id {
            continue;
        }
        let sched = canonical_vocab_schedule_value(&v.mastery, v.next_review_at, v.review_count);
        let observed = base.is_observed_legacy_state(
            "vocab",
            v_id,
            "exists",
            "",
            v.updated_at,
            &v.updated_by_device,
            local_hash,
        ) && base.is_observed_legacy_state(
            "vocab",
            v_id,
            "schedule",
            &sched,
            v.updated_at,
            &v.updated_by_device,
            local_hash,
        );
        if !observed
            || pending.vocab_adds.contains(v_id)
            || pending.vocab_mastery.contains(v_id)
            || dirty
                .iter()
                .any(|(d, eid, _, _)| *d == SyncDomain::VocabWords && eid == v_id)
            || tombstone_ts.is_some_and(|dts| {
                v.updated_at > dts
                    && is_local_device_or_post_m1_stamp(local, &v.updated_by_device)
            })
        {
            return true;
        }
    }
    let mut book_chat_ids = BTreeSet::new();
    for (chat_id, ch) in &local.library.chats {
        if ch.book_id != book_id {
            continue;
        }
        book_chat_ids.insert(chat_id.as_str());
        let observed = base.is_observed_legacy_state(
            "chat",
            chat_id,
            "exists",
            "",
            ch.updated_at,
            &ch.updated_by_device,
            local_hash,
        ) && base.is_observed_legacy_state(
            "chat",
            chat_id,
            "title",
            &ch.title,
            ch.updated_at,
            &ch.updated_by_device,
            local_hash,
        );
        if !observed
            || pending.chat_creates.contains(chat_id)
            || pending.chat_renames.contains(chat_id)
            || dirty
                .iter()
                .any(|(d, eid, _, _)| *d == SyncDomain::Chats && eid == chat_id)
            || tombstone_ts.is_some_and(|dts| {
                ch.updated_at > dts
                    && is_local_device_or_post_m1_stamp(local, &ch.updated_by_device)
            })
        {
            return true;
        }
    }
    for (msg_id, msg) in &local.library.chat_messages {
        if !book_chat_ids.contains(msg.chat_id.as_str()) {
            continue;
        }
        let observed = base.is_observed_legacy_state(
            "chat_message",
            msg_id,
            "exists",
            "",
            msg.created_at,
            PRE_SYNC_DEVICE_SENTINEL,
            local_hash,
        );
        if !observed
            || pending.chat_message_adds.contains(msg_id)
            || dirty
                .iter()
                .any(|(d, eid, _, _)| *d == SyncDomain::ChatMessages && eid == msg_id)
            || tombstone_ts.is_some_and(|dts| msg.created_at > dts)
        {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn classify_overlapping_book(
    local_book: &MaterializedBook,
    remote_bp: &crate::sync::merge::BookProjection,
    remote_rs: Option<&ReadingPosition>,
    local: &LocalInventory,
    baseline: Option<&MigrationBaseline>,
    pending: &PendingEventIndex,
    dirty: &DirtyIndex,
    allow_keep_both: bool,
    counts: &mut PreviewSummaryCounts,
    proven_edits: &mut Vec<ProvenLocalEditSummary>,
    conflicts: &mut Vec<ConflictItem>,
    blockers: &mut Vec<RecoveryBlocker>,
) -> RecoveryResult<()> {
    let book_id = &local_book.id;
    let local_pos = local_book.normalized_reading_position()?;
    let base_book = baseline.and_then(|b| b.books.get(book_id));
    let base_max_ts = baseline.and_then(baseline_max_legacy_ts);
    let same_post_m1_owner = base_book.is_some_and(|bb| {
        is_same_device_post_m1_owner(local, baseline, bb.legacy_updated_by_device_hash.as_deref())
    });

    let mut any_diff = false;

    // 1. Reading state comparison
    let remote_pos_matches = remote_rs == Some(&local_pos);
    let baseline_pos_matches = base_book
        .and_then(|bb| bb.reading_position.to_position().ok())
        .as_ref()
        == Some(&local_pos);

    if !remote_pos_matches {
        any_diff = true;
        if baseline_pos_matches {
            counts.stale_local_rows_covered_by_baseline += 1;
        } else {
            let pending_status =
                pending.classify_book_reading_edit(book_id, local_book, local, baseline);
            let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
            let in_dirty = dirty.contains(&(
                SyncDomain::ReadingStates,
                book_id.clone(),
                String::new(),
                "position".to_string(),
            ));
            let in_pending = in_pending_legacy || in_dirty;
            let local_pos_canon = canonical_reading_position_value(
                &local_book.status_raw,
                local_book.progress,
                local_book.current_cfi.as_deref(),
            );
            let is_covered_stale = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && base_book.is_some_and(|bb| {
                    local_book.updated_at < bb.legacy_updated_at
                        && baseline.is_some_and(|b| {
                            b.is_observed_legacy_state(
                                "book",
                                book_id,
                                "reading_state",
                                &local_pos_canon,
                                local_book.updated_at,
                                &local_book.updated_by_device,
                                local.local_device_id_hash.as_deref(),
                            )
                        })
                });
            let is_post_m1_local = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && same_post_m1_owner
                && base_book.is_some_and(|bb| {
                    local_book.updated_at > bb.legacy_updated_at
                        && base_max_ts.is_some_and(|m| local_book.updated_at > m)
                        && is_local_device_or_post_m1_stamp(local, &local_book.updated_by_device)
                });
            let remote_changed_since_baseline = base_book
                .and_then(|bb| bb.reading_position.to_position().ok())
                .as_ref()
                != remote_rs;

            if is_covered_stale {
                counts.stale_local_rows_covered_by_baseline += 1;
            } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                    entity_kind: "book".to_string(),
                    entity_id: book_id.clone(),
                    reason: "unobserved or stale legacy pending reading progress edit is not strictly newer than baseline or disagrees with local row; preserve local state and resolve before publication".to_string(),
                });
            } else if in_pending || (is_post_m1_local && !remote_changed_since_baseline) {
                proven_edits.push(ProvenLocalEditSummary {
                    domain: SyncDomain::ReadingStates,
                    entity_id: book_id.clone(),
                    field: Some("position".to_string()),
                    reason: if in_pending {
                        "proven unpublished reading progress edit".to_string()
                    } else {
                        "proven post-M1 local reading progress edit".to_string()
                    },
                });
            } else {
                let mut choices = vec![
                    ConflictDecisionChoice::KeepRemoteOrBaseline,
                    ConflictDecisionChoice::KeepLocalAsNewEdit,
                ];
                if allow_keep_both {
                    choices.push(ConflictDecisionChoice::KeepBothAsConflict);
                }
                conflicts.push(ConflictItem {
                    conflict_id: format!("book:{book_id}:reading_state"),
                    kind: if is_post_m1_local && remote_changed_since_baseline {
                        ConflictKind::ConcurrentLocalAndRemoteEdit
                    } else {
                        ConflictKind::AmbiguousFieldDifference
                    },
                    domain: SyncDomain::ReadingStates,
                    entity_id: book_id.clone(),
                    field: Some("position".to_string()),
                    local_summary: format!(
                        "{} {}% {:?}",
                        local_pos.status.as_str(),
                        local_pos.progress,
                        local_pos.locator
                    ),
                    remote_or_baseline_summary: remote_rs
                        .map(|p| format!("{} {}% {:?}", p.status.as_str(), p.progress, p.locator))
                        .unwrap_or_else(|| "none".to_string()),
                    requires_decision: true,
                    allowed_choices: choices,
                });
            }
        }
    }

    // 2. Book metadata fields (title, author, description, genre)
    let check_field = |field: &str,
                       local_val: String,
                       remote_val: String,
                       base_val: Option<String>,
                       counts: &mut PreviewSummaryCounts,
                       proven_edits: &mut Vec<ProvenLocalEditSummary>,
                       conflicts: &mut Vec<ConflictItem>,
                       blockers: &mut Vec<RecoveryBlocker>| {
        if local_val == remote_val {
            return false;
        }
        if base_val.as_deref() == Some(local_val.as_str()) {
            counts.stale_local_rows_covered_by_baseline += 1;
            return true;
        }
        let pending_status = pending.classify_book_meta_edit(
            book_id,
            field,
            &local_val,
            local_book,
            local,
            baseline,
        );
        let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
        let in_dirty = dirty.contains(&(
            SyncDomain::Books,
            book_id.clone(),
            String::new(),
            field.to_string(),
        ));
        let in_pending = in_pending_legacy || in_dirty;
        let is_covered_stale = !in_pending
            && pending_status != PendingLegacyStatus::AmbiguousOrStale
            && base_book.is_some_and(|bb| {
                local_book.updated_at < bb.legacy_updated_at
                    && baseline.is_some_and(|b| {
                        b.is_observed_legacy_state(
                            "book",
                            book_id,
                            field,
                            &local_val,
                            local_book.updated_at,
                            &local_book.updated_by_device,
                            local.local_device_id_hash.as_deref(),
                        )
                    })
            });
        let is_post_m1_local = !in_pending
            && pending_status != PendingLegacyStatus::AmbiguousOrStale
            && same_post_m1_owner
            && base_book.is_some_and(|bb| {
                local_book.updated_at > bb.legacy_updated_at
                    && base_max_ts.is_some_and(|m| local_book.updated_at > m)
                    && is_local_device_or_post_m1_stamp(local, &local_book.updated_by_device)
            });
        let remote_changed = base_val.as_deref() != Some(remote_val.as_str());

        if is_covered_stale {
            counts.stale_local_rows_covered_by_baseline += 1;
        } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
            blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                entity_kind: "book".to_string(),
                entity_id: book_id.clone(),
                reason: format!(
                    "unobserved or stale legacy pending book.{field} edit is not strictly newer than baseline or disagrees with local row"
                ),
            });
        } else if in_dirty || ((in_pending_legacy || is_post_m1_local) && !remote_changed) {
            proven_edits.push(ProvenLocalEditSummary {
                domain: SyncDomain::Books,
                entity_id: book_id.clone(),
                field: Some(field.to_string()),
                reason: if in_pending {
                    format!("proven unpublished book {field} edit")
                } else {
                    format!("proven post-M1 local book {field} edit")
                },
            });
        } else if in_pending_legacy && remote_changed {
            blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                entity_kind: "book".to_string(),
                entity_id: book_id.clone(),
                reason: format!(
                    "legacy pending book.{field} edit conflicts with newer remote v2 edit; preserve both and re-preview after resolving"
                ),
            });
        } else {
            conflicts.push(ConflictItem {
                conflict_id: format!("book:{book_id}:{field}"),
                kind: if is_post_m1_local && remote_changed {
                    ConflictKind::ConcurrentLocalAndRemoteEdit
                } else {
                    ConflictKind::AmbiguousFieldDifference
                },
                domain: SyncDomain::Books,
                entity_id: book_id.clone(),
                field: Some(field.to_string()),
                local_summary: local_val,
                remote_or_baseline_summary: remote_val,
                requires_decision: true,
                allowed_choices: vec![
                    ConflictDecisionChoice::KeepRemoteOrBaseline,
                    ConflictDecisionChoice::KeepLocalAsNewEdit,
                ],
            });
        }
        true
    };

    if check_field(
        "title",
        local_book.title.clone(),
        remote_bp.title.clone().unwrap_or_default(),
        base_book.map(|b| b.title.clone()),
        counts,
        proven_edits,
        conflicts,
        blockers,
    ) {
        any_diff = true;
    }
    if check_field(
        "author",
        local_book.author.clone(),
        remote_bp.author.clone().unwrap_or_default(),
        base_book.map(|b| b.author.clone()),
        counts,
        proven_edits,
        conflicts,
        blockers,
    ) {
        any_diff = true;
    }
    if check_field(
        "description",
        local_book.description.clone().unwrap_or_default(),
        remote_bp.description.clone().unwrap_or_default(),
        base_book.map(|b| b.description.clone().unwrap_or_default()),
        counts,
        proven_edits,
        conflicts,
        blockers,
    ) {
        any_diff = true;
    }
    if check_field(
        "genre",
        local_book.genre.clone().unwrap_or_default(),
        remote_bp.genre.clone().unwrap_or_default(),
        base_book.map(|b| b.genre.clone().unwrap_or_default()),
        counts,
        proven_edits,
        conflicts,
        blockers,
    ) {
        any_diff = true;
    }

    if !any_diff {
        counts.books_overlapping_identical += 1;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn classify_local_non_book_entities(
    local: &LocalInventory,
    baseline: Option<&MigrationBaseline>,
    baseline_writer: Option<WriterId>,
    candidate_state: &ReplicaState,
    candidate_proj: &ReplicaProjection,
    suppressed_books: &[String],
    pending: &PendingEventIndex,
    dirty: &DirtyIndex,
    allow_keep_both: bool,
    counts: &mut PreviewSummaryCounts,
    proven_edits: &mut Vec<ProvenLocalEditSummary>,
    conflicts: &mut Vec<ConflictItem>,
    blockers: &mut Vec<RecoveryBlocker>,
) -> RecoveryResult<()> {
    let suppressed_book_set: BTreeSet<&str> = suppressed_books.iter().map(String::as_str).collect();
    let base_max_ts = baseline.and_then(baseline_max_legacy_ts);
    let local_already_v2 = local
        .local_sync_state
        .as_ref()
        .is_some_and(|s| s.capture_state != CaptureState::Inactive);
    let local_hash = local.local_device_id_hash.as_deref();

    // 1. Highlights (immutable anchor checks + note/color edits + proven deletes)
    for (hl_id, hl) in &local.library.highlights {
        if suppressed_book_set.contains(hl.book_id.as_str()) {
            continue;
        }
        if let Some(remote_rec) = candidate_state.highlights.get(hl_id) {
            if remote_rec.book_id != hl.book_id
                || remote_rec.cfi_range != hl.cfi_range
                || remote_rec.text_content != hl.text_content
            {
                conflicts.push(ConflictItem {
                    conflict_id: format!("highlight:{hl_id}:anchor"),
                    kind: ConflictKind::AnchorMismatch,
                    domain: SyncDomain::Highlights,
                    entity_id: hl_id.clone(),
                    field: Some("anchor".to_string()),
                    local_summary: format!("book={} cfi={}", hl.book_id, hl.cfi_range),
                    remote_or_baseline_summary: format!(
                        "book={} cfi={}",
                        remote_rec.book_id, remote_rec.cfi_range
                    ),
                    requires_decision: true,
                    allowed_choices: vec![],
                });
                continue;
            }
        }
        if let Some(remote_hp) = candidate_proj.highlights.get(hl_id) {
            let base_hl = baseline.and_then(|b| b.highlights.get(hl_id));
            let same_owner = base_hl.is_some_and(|bh| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bh.legacy_updated_by_device_hash.as_deref(),
                )
            });
            // Check note
            if remote_hp.note != hl.note {
                if base_hl.map(|bh| bh.note.as_ref()) == Some(hl.note.as_ref()) {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else {
                    let pending_status =
                        pending.classify_highlight_note_edit(hl_id, hl, local, baseline);
                    let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                    let in_dirty = dirty.contains(&(
                        SyncDomain::Highlights,
                        hl_id.clone(),
                        String::new(),
                        "note".to_string(),
                    ));
                    let in_pending = in_pending_legacy || in_dirty;
                    let is_covered_stale = !in_pending
                        && pending_status != PendingLegacyStatus::AmbiguousOrStale
                        && base_hl.is_some_and(|bh| {
                            hl.updated_at < bh.legacy_updated_at
                                && baseline.is_some_and(|b| {
                                    b.is_observed_legacy_state(
                                        "highlight",
                                        hl_id,
                                        "note",
                                        hl.note.as_deref().unwrap_or(""),
                                        hl.updated_at,
                                        &hl.updated_by_device,
                                        local.local_device_id_hash.as_deref(),
                                    )
                                })
                        });
                    let is_post_m1 = !in_pending
                        && pending_status != PendingLegacyStatus::AmbiguousOrStale
                        && same_owner
                        && base_hl.is_some_and(|bh| {
                            hl.updated_at > bh.legacy_updated_at
                                && base_max_ts.is_some_and(|m| hl.updated_at > m)
                                && is_local_device_or_post_m1_stamp(local, &hl.updated_by_device)
                        });
                    let remote_changed =
                        base_hl.map(|bh| bh.note.as_ref()) != Some(remote_hp.note.as_ref());
                    if is_covered_stale {
                        counts.stale_local_rows_covered_by_baseline += 1;
                    } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                        blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                            entity_kind: "highlight".to_string(),
                            entity_id: hl_id.clone(),
                            reason: "unobserved or stale legacy pending highlight.note edit is not strictly newer than baseline or disagrees with local row".to_string(),
                        });
                    } else if in_pending || (is_post_m1 && !remote_changed) {
                        proven_edits.push(ProvenLocalEditSummary {
                            domain: SyncDomain::Highlights,
                            entity_id: hl_id.clone(),
                            field: Some("note".to_string()),
                            reason: "proven unpublished highlight note edit".to_string(),
                        });
                    } else {
                        let mut choices = vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ];
                        if allow_keep_both {
                            choices.push(ConflictDecisionChoice::KeepBothAsConflict);
                        }
                        conflicts.push(ConflictItem {
                            conflict_id: format!("highlight:{hl_id}:note"),
                            kind: if is_post_m1 && remote_changed {
                                ConflictKind::ConcurrentLocalAndRemoteEdit
                            } else {
                                ConflictKind::AmbiguousFieldDifference
                            },
                            domain: SyncDomain::Highlights,
                            entity_id: hl_id.clone(),
                            field: Some("note".to_string()),
                            local_summary: format!("{:?}", hl.note),
                            remote_or_baseline_summary: format!("{:?}", remote_hp.note),
                            requires_decision: true,
                            allowed_choices: choices,
                        });
                    }
                }
            }
            // Check color
            if remote_hp.color.as_deref() != Some(hl.color.as_str()) {
                if base_hl.map(|bh| bh.color.as_str()) == Some(hl.color.as_str()) {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else {
                    let pending_status =
                        pending.classify_highlight_color_edit(hl_id, hl, local, baseline);
                    let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                    let in_dirty = dirty.contains(&(
                        SyncDomain::Highlights,
                        hl_id.clone(),
                        String::new(),
                        "color".to_string(),
                    ));
                    let in_pending = in_pending_legacy || in_dirty;
                    let is_covered_stale = !in_pending
                        && pending_status != PendingLegacyStatus::AmbiguousOrStale
                        && base_hl.is_some_and(|bh| {
                            hl.updated_at < bh.legacy_updated_at
                                && baseline.is_some_and(|b| {
                                    b.is_observed_legacy_state(
                                        "highlight",
                                        hl_id,
                                        "color",
                                        &hl.color,
                                        hl.updated_at,
                                        &hl.updated_by_device,
                                        local.local_device_id_hash.as_deref(),
                                    )
                                })
                        });
                    let is_post_m1 = !in_pending
                        && pending_status != PendingLegacyStatus::AmbiguousOrStale
                        && same_owner
                        && base_hl.is_some_and(|bh| {
                            hl.updated_at > bh.legacy_updated_at
                                && base_max_ts.is_some_and(|m| hl.updated_at > m)
                                && is_local_device_or_post_m1_stamp(local, &hl.updated_by_device)
                        });
                    let remote_changed =
                        base_hl.map(|bh| bh.color.as_str()) != remote_hp.color.as_deref();
                    if is_covered_stale {
                        counts.stale_local_rows_covered_by_baseline += 1;
                    } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                        blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                            entity_kind: "highlight".to_string(),
                            entity_id: hl_id.clone(),
                            reason: "unobserved or stale legacy pending highlight.color edit is not strictly newer than baseline or disagrees with local row".to_string(),
                        });
                    } else if in_dirty || ((in_pending_legacy || is_post_m1) && !remote_changed) {
                        proven_edits.push(ProvenLocalEditSummary {
                            domain: SyncDomain::Highlights,
                            entity_id: hl_id.clone(),
                            field: Some("color".to_string()),
                            reason: "proven unpublished highlight color edit".to_string(),
                        });
                    } else if in_pending_legacy && remote_changed {
                        blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                            entity_kind: "highlight".to_string(),
                            entity_id: hl_id.clone(),
                            reason: "legacy pending highlight.color edit conflicts with newer remote v2 edit".to_string(),
                        });
                    } else {
                        conflicts.push(ConflictItem {
                            conflict_id: format!("highlight:{hl_id}:color"),
                            kind: if is_post_m1 && remote_changed {
                                ConflictKind::ConcurrentLocalAndRemoteEdit
                            } else {
                                ConflictKind::AmbiguousFieldDifference
                            },
                            domain: SyncDomain::Highlights,
                            entity_id: hl_id.clone(),
                            field: Some("color".to_string()),
                            local_summary: hl.color.clone(),
                            remote_or_baseline_summary: remote_hp
                                .color
                                .clone()
                                .unwrap_or_default(),
                            requires_decision: true,
                            allowed_choices: vec![
                                ConflictDecisionChoice::KeepRemoteOrBaseline,
                                ConflictDecisionChoice::KeepLocalAsNewEdit,
                            ],
                        });
                    }
                }
            }
        } else {
            let tomb_ts = baseline.and_then(|b| b.tombstone_ts("highlight", hl_id));
            let tombstoned = tomb_ts.is_some() || candidate_state.highlights.contains_key(hl_id);
            if tombstoned {
                let in_pending = pending.highlight_adds.contains(hl_id)
                    || pending.highlight_notes.contains(hl_id)
                    || pending.highlight_colors.contains(hl_id)
                    || dirty
                        .iter()
                        .any(|(d, eid, _, _)| *d == SyncDomain::Highlights && eid == hl_id);
                let proven_observed_stale = !in_pending
                    && tomb_ts.is_some_and(|dts| hl.updated_at <= dts)
                    && baseline.is_some_and(|b| {
                        b.is_observed_legacy_state(
                            "highlight",
                            hl_id,
                            "exists",
                            "",
                            hl.updated_at,
                            &hl.updated_by_device,
                            local_hash,
                        ) && b.is_observed_legacy_state(
                            "highlight",
                            hl_id,
                            "note",
                            hl.note.as_deref().unwrap_or(""),
                            hl.updated_at,
                            &hl.updated_by_device,
                            local_hash,
                        ) && b.is_observed_legacy_state(
                            "highlight",
                            hl_id,
                            "color",
                            &hl.color,
                            hl.updated_at,
                            &hl.updated_by_device,
                            local_hash,
                        )
                    });
                if proven_observed_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else {
                    conflicts.push(ConflictItem {
                        conflict_id: format!("highlight:{hl_id}:deleted_vs_local_edit"),
                        kind: ConflictKind::DeletedInBaselineWithLocalEdit,
                        domain: SyncDomain::Highlights,
                        entity_id: hl_id.clone(),
                        field: Some("lifecycle".to_string()),
                        local_summary: format!("unpublished or unverified highlight {hl_id}"),
                        remote_or_baseline_summary: "deleted in migrated library".to_string(),
                        requires_decision: true,
                        allowed_choices: vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ],
                    });
                }
            } else {
                proven_edits.push(ProvenLocalEditSummary {
                    domain: SyncDomain::Highlights,
                    entity_id: hl_id.clone(),
                    field: None,
                    reason: if pending.highlight_adds.contains(hl_id) {
                        "proven unpublished offline highlight in outbox".to_string()
                    } else {
                        "proven unpublished offline/post-M1 highlight".to_string()
                    },
                });
            }
        }
    }
    for hl_id in candidate_proj.highlights.keys() {
        if !local.library.highlights.contains_key(hl_id) {
            match classify_local_delete(
                local,
                pending,
                baseline,
                candidate_state,
                baseline_writer,
                "highlight",
                hl_id,
            ) {
                LocalDeleteDisposition::ProvenSafeToApply => {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Highlights,
                        entity_id: hl_id.clone(),
                        field: Some("lifecycle".to_string()),
                        reason: "proven unpublished local highlight deletion".to_string(),
                    });
                }
                LocalDeleteDisposition::Unverifiable(reason) => {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "highlight".to_string(),
                        entity_id: hl_id.clone(),
                        reason,
                    });
                }
                LocalDeleteDisposition::None => {}
            }
        }
    }

    // 2. Bookmarks (anchor check + additions + proven deletes)
    for (bm_id, bm) in &local.library.bookmarks {
        if suppressed_book_set.contains(bm.book_id.as_str()) {
            continue;
        }
        if let Some(remote_rec) = candidate_state.bookmarks.get(bm_id) {
            if remote_rec.book_id != bm.book_id || remote_rec.cfi != bm.cfi {
                conflicts.push(ConflictItem {
                    conflict_id: format!("bookmark:{bm_id}:anchor"),
                    kind: ConflictKind::AnchorMismatch,
                    domain: SyncDomain::Bookmarks,
                    entity_id: bm_id.clone(),
                    field: Some("anchor".to_string()),
                    local_summary: format!("book={} cfi={}", bm.book_id, bm.cfi),
                    remote_or_baseline_summary: format!(
                        "book={} cfi={}",
                        remote_rec.book_id, remote_rec.cfi
                    ),
                    requires_decision: true,
                    allowed_choices: vec![],
                });
                continue;
            }
        }
        if candidate_proj.bookmarks.contains_key(bm_id) {
            continue;
        }
        let tomb_ts = baseline.and_then(|b| b.tombstone_ts("bookmark", bm_id));
        let tombstoned = tomb_ts.is_some() || candidate_state.bookmarks.contains_key(bm_id);
        if tombstoned {
            let observed_stale = !pending.bookmark_adds.contains(bm_id)
                && tomb_ts.is_some_and(|dts| bm.updated_at <= dts)
                && baseline.is_some_and(|b| {
                    b.is_observed_legacy_state(
                        "bookmark",
                        bm_id,
                        "exists",
                        "",
                        bm.updated_at,
                        PRE_SYNC_DEVICE_SENTINEL,
                        local_hash,
                    )
                });
            if observed_stale {
                counts.stale_local_rows_covered_by_baseline += 1;
            } else {
                blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                    entity_kind: "bookmark".to_string(),
                    entity_id: bm_id.clone(),
                    reason: "local bookmark exists while deleted in migrated library and is not proven stale in baseline".to_string(),
                });
            }
        } else {
            proven_edits.push(ProvenLocalEditSummary {
                domain: SyncDomain::Bookmarks,
                entity_id: bm_id.clone(),
                field: None,
                reason: "unpublished local bookmark".to_string(),
            });
        }
    }
    for bm_id in candidate_proj.bookmarks.keys() {
        if !local.library.bookmarks.contains_key(bm_id) {
            match classify_local_delete(
                local,
                pending,
                baseline,
                candidate_state,
                baseline_writer,
                "bookmark",
                bm_id,
            ) {
                LocalDeleteDisposition::ProvenSafeToApply => {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Bookmarks,
                        entity_id: bm_id.clone(),
                        field: Some("lifecycle".to_string()),
                        reason: "proven unpublished local bookmark deletion".to_string(),
                    });
                }
                LocalDeleteDisposition::Unverifiable(reason) => {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "bookmark".to_string(),
                        entity_id: bm_id.clone(),
                        reason,
                    });
                }
                LocalDeleteDisposition::None => {}
            }
        }
    }

    // 3. Vocab words (anchor check + updates + proven deletes)
    for (v_id, v) in &local.library.vocab_words {
        if suppressed_book_set.contains(v.book_id.as_str()) {
            continue;
        }
        if let Some(remote_rec) = candidate_state.vocab_words.get(v_id) {
            if remote_rec.book_id != v.book_id
                || remote_rec.word != v.word
                || remote_rec.definition != v.definition
                || remote_rec.context_sentence != v.context_sentence
                || remote_rec.context_explanation != v.context_explanation
                || remote_rec.cfi != v.cfi
            {
                conflicts.push(ConflictItem {
                    conflict_id: format!("vocab:{v_id}:anchor"),
                    kind: ConflictKind::AnchorMismatch,
                    domain: SyncDomain::VocabWords,
                    entity_id: v_id.clone(),
                    field: Some("anchor".to_string()),
                    local_summary: format!("book={} word={}", v.book_id, v.word),
                    remote_or_baseline_summary: format!(
                        "book={} word={}",
                        remote_rec.book_id, remote_rec.word
                    ),
                    requires_decision: true,
                    allowed_choices: vec![],
                });
                continue;
            }
        }
        if let Some(remote_vp) = candidate_proj.vocab_words.get(v_id) {
            let base_v = baseline.and_then(|b| b.vocab_words.get(v_id));
            let local_rc_u64 = u64::try_from(v.review_count).unwrap_or(0);
            let base_rc_u64 = base_v
                .map(|bv| u64::try_from(bv.review_count).unwrap_or(0))
                .unwrap_or(0);
            let review_differs_from_base = !local_already_v2 && local_rc_u64 != base_rc_u64;
            let sched_differs_from_remote = remote_vp.mastery.as_str() != v.mastery
                || remote_vp.next_review_at != v.next_review_at;
            if sched_differs_from_remote || review_differs_from_base {
                let pending_status =
                    pending.classify_vocab_schedule_edit(v_id, v, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty
                    .iter()
                    .any(|(d, eid, _, _)| *d == SyncDomain::VocabWords && eid == v_id);
                let in_pending = in_pending_legacy || in_dirty;
                let sched_canon =
                    canonical_vocab_schedule_value(&v.mastery, v.next_review_at, v.review_count);
                let is_covered_stale = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && base_v.is_some_and(|bv| {
                        v.updated_at <= bv.legacy_updated_at
                            && baseline.is_some_and(|b| {
                                b.is_observed_legacy_state(
                                    "vocab",
                                    v_id,
                                    "schedule",
                                    &sched_canon,
                                    v.updated_at,
                                    &v.updated_by_device,
                                    local.local_device_id_hash.as_deref(),
                                )
                            })
                    });
                let same_owner = base_v.is_some_and(|bv| {
                    is_same_device_post_m1_owner(
                        local,
                        baseline,
                        bv.legacy_updated_by_device_hash.as_deref(),
                    )
                });
                let is_post_m1 = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && same_owner
                    && base_v.is_some_and(|bv| {
                        v.updated_at > bv.legacy_updated_at
                            && base_max_ts.is_some_and(|m| v.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &v.updated_by_device)
                    });
                let remote_sched_changed = base_v.is_some_and(|bv| {
                    bv.mastery != remote_vp.mastery.as_str()
                        || bv.next_review_at != remote_vp.next_review_at
                });
                if is_covered_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "vocab".to_string(),
                        entity_id: v_id.clone(),
                        reason: "unobserved or stale legacy pending vocab.mastery edit is not strictly newer than baseline or disagrees with local row".to_string(),
                    });
                } else if !local_already_v2 && local_rc_u64 < base_rc_u64 {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "vocab".to_string(),
                        entity_id: v_id.clone(),
                        reason: format!(
                            "unobserved local vocab review_count ({local_rc_u64}) is lower than baseline ({base_rc_u64})"
                        ),
                    });
                } else if in_pending_legacy && sched_differs_from_remote && remote_sched_changed {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "vocab".to_string(),
                        entity_id: v_id.clone(),
                        reason: "legacy pending vocab.mastery edit conflicts with newer remote v2 schedule edit".to_string(),
                    });
                } else if in_dirty
                    || ((in_pending_legacy || is_post_m1)
                        && (!sched_differs_from_remote || !remote_sched_changed))
                {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::VocabWords,
                        entity_id: v_id.clone(),
                        field: Some("schedule".to_string()),
                        reason: "proven unpublished vocabulary update".to_string(),
                    });
                } else {
                    conflicts.push(ConflictItem {
                        conflict_id: format!("vocab:{v_id}:schedule"),
                        kind: ConflictKind::AmbiguousFieldDifference,
                        domain: SyncDomain::VocabWords,
                        entity_id: v_id.clone(),
                        field: Some("schedule".to_string()),
                        local_summary: format!("{} reviews={}", v.mastery, v.review_count),
                        remote_or_baseline_summary: format!(
                            "{} reviews={}",
                            remote_vp.mastery.as_str(),
                            remote_vp.review_count
                        ),
                        requires_decision: true,
                        allowed_choices: vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ],
                    });
                }
            }
        } else {
            let tomb_ts = baseline.and_then(|b| b.tombstone_ts("vocab", v_id));
            let tombstoned = tomb_ts.is_some() || candidate_state.vocab_words.contains_key(v_id);
            if tombstoned {
                let sched_canon =
                    canonical_vocab_schedule_value(&v.mastery, v.next_review_at, v.review_count);
                let observed_stale = !pending.vocab_adds.contains(v_id)
                    && !pending.vocab_mastery.contains(v_id)
                    && tomb_ts.is_some_and(|dts| v.updated_at <= dts)
                    && baseline.is_some_and(|b| {
                        b.is_observed_legacy_state(
                            "vocab",
                            v_id,
                            "exists",
                            "",
                            v.updated_at,
                            &v.updated_by_device,
                            local_hash,
                        ) && b.is_observed_legacy_state(
                            "vocab",
                            v_id,
                            "schedule",
                            &sched_canon,
                            v.updated_at,
                            &v.updated_by_device,
                            local_hash,
                        )
                    });
                if observed_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "vocab".to_string(),
                        entity_id: v_id.clone(),
                        reason: "local vocabulary word exists while deleted in migrated library and is not proven stale in baseline".to_string(),
                    });
                }
            } else {
                proven_edits.push(ProvenLocalEditSummary {
                    domain: SyncDomain::VocabWords,
                    entity_id: v_id.clone(),
                    field: None,
                    reason: "unpublished local vocabulary word".to_string(),
                });
            }
        }
    }
    for v_id in candidate_proj.vocab_words.keys() {
        if !local.library.vocab_words.contains_key(v_id) {
            match classify_local_delete(
                local,
                pending,
                baseline,
                candidate_state,
                baseline_writer,
                "vocab",
                v_id,
            ) {
                LocalDeleteDisposition::ProvenSafeToApply => {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::VocabWords,
                        entity_id: v_id.clone(),
                        field: Some("lifecycle".to_string()),
                        reason: "proven unpublished local vocabulary deletion".to_string(),
                    });
                }
                LocalDeleteDisposition::Unverifiable(reason) => {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "vocab".to_string(),
                        entity_id: v_id.clone(),
                        reason,
                    });
                }
                LocalDeleteDisposition::None => {}
            }
        }
    }

    // 4. Collections & memberships (edits + proven deletes/removes)
    for (col_id, col) in &local.library.collections {
        if let Some(remote_cp) = candidate_proj.collections.get(col_id) {
            let base_c = baseline.and_then(|b| b.collections.get(col_id));
            let same_owner = base_c.is_some_and(|bc| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bc.legacy_updated_by_device_hash.as_deref(),
                )
            });
            if remote_cp.name.as_deref() != Some(col.name.as_str()) {
                let pending_status =
                    pending.classify_collection_rename(col_id, col, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty.contains(&(
                    SyncDomain::Collections,
                    col_id.clone(),
                    String::new(),
                    "name".to_string(),
                ));
                let in_pending = in_pending_legacy || in_dirty;
                let is_covered_stale = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && base_c.is_some_and(|bc| {
                        col.updated_at <= bc.legacy_updated_at
                            && baseline.is_some_and(|b| {
                                b.is_observed_legacy_state(
                                    "collection",
                                    col_id,
                                    "name",
                                    &col.name,
                                    col.updated_at,
                                    &col.updated_by_device,
                                    local.local_device_id_hash.as_deref(),
                                )
                            })
                    });
                let is_post_m1 = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && same_owner
                    && base_c.is_some_and(|bc| {
                        col.updated_at > bc.legacy_updated_at
                            && base_max_ts.is_some_and(|m| col.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &col.updated_by_device)
                    });
                let remote_changed =
                    base_c.map(|bc| bc.name.as_str()) != remote_cp.name.as_deref();
                if is_covered_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection".to_string(),
                        entity_id: col_id.clone(),
                        reason: "unobserved or stale legacy pending collection.rename is not strictly newer than baseline or disagrees with local row".to_string(),
                    });
                } else if in_dirty || ((in_pending_legacy || is_post_m1) && !remote_changed) {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Collections,
                        entity_id: col_id.clone(),
                        field: Some("name".to_string()),
                        reason: "proven unpublished collection rename".to_string(),
                    });
                } else if in_pending_legacy && remote_changed {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection".to_string(),
                        entity_id: col_id.clone(),
                        reason: "legacy pending collection.rename conflicts with newer remote v2 edit".to_string(),
                    });
                } else {
                    conflicts.push(ConflictItem {
                        conflict_id: format!("collection:{col_id}:name"),
                        kind: ConflictKind::AmbiguousFieldDifference,
                        domain: SyncDomain::Collections,
                        entity_id: col_id.clone(),
                        field: Some("name".to_string()),
                        local_summary: col.name.clone(),
                        remote_or_baseline_summary: remote_cp.name.clone().unwrap_or_default(),
                        requires_decision: true,
                        allowed_choices: vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ],
                    });
                }
            }
            if remote_cp.sort_order != col.sort_order {
                let pending_status =
                    pending.classify_collection_reorder(col_id, col, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty.contains(&(
                    SyncDomain::Collections,
                    col_id.clone(),
                    String::new(),
                    "sort_order".to_string(),
                ));
                let in_pending = in_pending_legacy || in_dirty;
                let is_covered_stale = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && base_c.is_some_and(|bc| {
                        col.updated_at <= bc.legacy_updated_at
                            && baseline.is_some_and(|b| {
                                b.is_observed_legacy_state(
                                    "collection",
                                    col_id,
                                    "sort_order",
                                    &col.sort_order.to_string(),
                                    col.updated_at,
                                    &col.updated_by_device,
                                    local.local_device_id_hash.as_deref(),
                                )
                            })
                    });
                let is_post_m1 = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && same_owner
                    && base_c.is_some_and(|bc| {
                        col.updated_at > bc.legacy_updated_at
                            && base_max_ts.is_some_and(|m| col.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &col.updated_by_device)
                    });
                let remote_changed =
                    base_c.map(|bc| bc.sort_order) != Some(i64::from(remote_cp.sort_order));
                if is_covered_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection".to_string(),
                        entity_id: col_id.clone(),
                        reason: "unobserved or stale legacy pending collection.reorder is not strictly newer than baseline or disagrees with local row".to_string(),
                    });
                } else if in_dirty || ((in_pending_legacy || is_post_m1) && !remote_changed) {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Collections,
                        entity_id: col_id.clone(),
                        field: Some("sort_order".to_string()),
                        reason: "proven unpublished collection reorder".to_string(),
                    });
                } else if in_pending_legacy && remote_changed {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection".to_string(),
                        entity_id: col_id.clone(),
                        reason: "legacy pending collection.reorder conflicts with newer remote v2 edit".to_string(),
                    });
                } else {
                    conflicts.push(ConflictItem {
                        conflict_id: format!("collection:{col_id}:sort_order"),
                        kind: ConflictKind::AmbiguousFieldDifference,
                        domain: SyncDomain::Collections,
                        entity_id: col_id.clone(),
                        field: Some("sort_order".to_string()),
                        local_summary: col.sort_order.to_string(),
                        remote_or_baseline_summary: remote_cp.sort_order.to_string(),
                        requires_decision: true,
                        allowed_choices: vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ],
                    });
                }
            }
        } else {
            let tomb_ts = baseline.and_then(|b| b.tombstone_ts("collection", col_id));
            let tombstoned = tomb_ts.is_some() || candidate_state.collections.contains_key(col_id);
            if tombstoned {
                let observed_stale = !pending.collection_creates.contains(col_id)
                    && !pending.collection_renames.contains(col_id)
                    && !pending.collection_reorders.contains(col_id)
                    && tomb_ts.is_some_and(|dts| col.updated_at <= dts)
                    && baseline.is_some_and(|b| {
                        b.is_observed_legacy_state(
                            "collection",
                            col_id,
                            "exists",
                            "",
                            col.updated_at,
                            &col.updated_by_device,
                            local_hash,
                        )
                    });
                if observed_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection".to_string(),
                        entity_id: col_id.clone(),
                        reason: "local collection exists while deleted in migrated library and is not proven stale in baseline".to_string(),
                    });
                }
            } else {
                proven_edits.push(ProvenLocalEditSummary {
                    domain: SyncDomain::Collections,
                    entity_id: col_id.clone(),
                    field: None,
                    reason: "unpublished local collection".to_string(),
                });
            }
        }
    }
    for col_id in candidate_proj.collections.keys() {
        if !local.library.collections.contains_key(col_id) {
            match classify_local_delete(
                local,
                pending,
                baseline,
                candidate_state,
                baseline_writer,
                "collection",
                col_id,
            ) {
                LocalDeleteDisposition::ProvenSafeToApply => {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Collections,
                        entity_id: col_id.clone(),
                        field: Some("lifecycle".to_string()),
                        reason: "proven unpublished local collection deletion".to_string(),
                    });
                }
                LocalDeleteDisposition::Unverifiable(reason) => {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection".to_string(),
                        entity_id: col_id.clone(),
                        reason,
                    });
                }
                LocalDeleteDisposition::None => {}
            }
        }
    }

    for ((col_id, book_id), local_m) in &local.library.memberships {
        if suppressed_book_set.contains(book_id.as_str()) {
            continue;
        }
        let already_present = candidate_proj
            .collection_memberships
            .iter()
            .any(|m| m.collection_id == *col_id && m.book_id == *book_id);
        if already_present {
            continue;
        }
        let key = format!("{col_id}:{book_id}");
        let base_tomb_ts = baseline.and_then(|b| b.tombstone_ts("collection_book", &key));
        let remote_mrec = candidate_state
            .collection_memberships
            .get(col_id)
            .and_then(|m| m.get(book_id));
        let remote_v2_removed = remote_mrec
            .is_some_and(|mrec| reg_has_non_baseline_author(&mrec.state, baseline_writer));
        let parent_col_v2_deleted = candidate_state.collections.get(col_id).is_some_and(|c| {
            !candidate_proj.collections.contains_key(col_id)
                && reg_has_non_baseline_author(&c.lifecycle, baseline_writer)
        });
        let pending_add_ts = pending.pending_membership_add_max_ts(col_id, book_id);
        let tombstoned = base_tomb_ts.is_some() || remote_mrec.is_some();

        if let Some(add_ts) = pending_add_ts {
            if remote_v2_removed || parent_col_v2_deleted {
                blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                    entity_kind: "collection_book".to_string(),
                    entity_id: key,
                    reason: "legacy pending collection membership add conflicts with newer v2 membership removal or collection deletion; preserve both and resolve before publication".to_string(),
                });
            } else if let Some(dts) = base_tomb_ts {
                if add_ts <= dts {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else if base_max_ts.is_some_and(|m| add_ts > m) {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::CollectionMemberships,
                        entity_id: col_id.clone(),
                        field: Some(book_id.clone()),
                        reason: "unpublished local collection membership".to_string(),
                    });
                } else {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection_book".to_string(),
                        entity_id: key,
                        reason: "ambiguous legacy pending collection membership add vs baseline tombstone".to_string(),
                    });
                }
            } else {
                proven_edits.push(ProvenLocalEditSummary {
                    domain: SyncDomain::CollectionMemberships,
                    entity_id: col_id.clone(),
                    field: Some(book_id.clone()),
                    reason: "unpublished local collection membership".to_string(),
                });
            }
        } else if tombstoned {
            let proven_stale = base_tomb_ts.is_some_and(|dts| local_m.updated_at <= dts)
                || baseline
                    .and_then(|b| b.collection_memberships.get(col_id))
                    .and_then(|m| m.get(book_id))
                    .is_some_and(|bm| local_m.updated_at <= bm.legacy_updated_at);
            if proven_stale {
                counts.stale_local_rows_covered_by_baseline += 1;
            } else {
                blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                    entity_kind: "collection_book".to_string(),
                    entity_id: key,
                    reason: "local collection membership exists while removed in migrated library and is not proven stale in baseline".to_string(),
                });
            }
        } else {
            proven_edits.push(ProvenLocalEditSummary {
                domain: SyncDomain::CollectionMemberships,
                entity_id: col_id.clone(),
                field: Some(book_id.clone()),
                reason: "unpublished local collection membership".to_string(),
            });
        }
    }
    for m in &candidate_proj.collection_memberships {
        let pair = (m.collection_id.clone(), m.book_id.clone());
        let key = format!("{}:{}", m.collection_id, m.book_id);
        if !local.library.memberships.contains_key(&pair) {
            match classify_local_delete(
                local,
                pending,
                baseline,
                candidate_state,
                baseline_writer,
                "collection_book",
                &key,
            ) {
                LocalDeleteDisposition::ProvenSafeToApply => {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::CollectionMemberships,
                        entity_id: m.collection_id.clone(),
                        field: Some(m.book_id.clone()),
                        reason: "proven unpublished local membership removal".to_string(),
                    });
                }
                LocalDeleteDisposition::Unverifiable(reason) => {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "collection_book".to_string(),
                        entity_id: key,
                        reason,
                    });
                }
                LocalDeleteDisposition::None => {}
            }
        }
    }

    // 5. Chats & messages (anchor check + title/pinned edits + proven deletes)
    for (chat_id, ch) in &local.library.chats {
        if suppressed_book_set.contains(ch.book_id.as_str()) {
            continue;
        }
        if let Some(remote_rec) = candidate_state.chats.get(chat_id) {
            if remote_rec.book_id != ch.book_id {
                conflicts.push(ConflictItem {
                    conflict_id: format!("chat:{chat_id}:anchor"),
                    kind: ConflictKind::AnchorMismatch,
                    domain: SyncDomain::Chats,
                    entity_id: chat_id.clone(),
                    field: Some("anchor".to_string()),
                    local_summary: format!("book={}", ch.book_id),
                    remote_or_baseline_summary: format!("book={}", remote_rec.book_id),
                    requires_decision: true,
                    allowed_choices: vec![],
                });
                continue;
            }
        }
        if let Some(remote_ch) = candidate_proj.chats.get(chat_id) {
            let base_ch = baseline.and_then(|b| b.chats.get(chat_id));
            let same_owner = base_ch.is_some_and(|bc| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bc.legacy_updated_by_device_hash.as_deref(),
                )
            });
            if remote_ch.title.as_deref() != Some(ch.title.as_str()) {
                let pending_status = pending.classify_chat_rename(chat_id, ch, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty.contains(&(
                    SyncDomain::Chats,
                    chat_id.clone(),
                    String::new(),
                    "title".to_string(),
                ));
                let in_pending = in_pending_legacy || in_dirty;
                let is_covered_stale = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && base_ch.is_some_and(|bc| {
                        ch.updated_at <= bc.legacy_updated_at
                            && baseline.is_some_and(|b| {
                                b.is_observed_legacy_state(
                                    "chat",
                                    chat_id,
                                    "title",
                                    &ch.title,
                                    ch.updated_at,
                                    &ch.updated_by_device,
                                    local.local_device_id_hash.as_deref(),
                                )
                            })
                    });
                let is_post_m1 = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && same_owner
                    && base_ch.is_some_and(|bc| {
                        ch.updated_at > bc.legacy_updated_at
                            && base_max_ts.is_some_and(|m| ch.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &ch.updated_by_device)
                    });
                let remote_changed =
                    base_ch.map(|bc| bc.title.as_str()) != remote_ch.title.as_deref();
                if is_covered_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else if pending_status == PendingLegacyStatus::AmbiguousOrStale && !in_dirty {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "chat".to_string(),
                        entity_id: chat_id.clone(),
                        reason: "unobserved or stale legacy pending chat.rename is not strictly newer than baseline or disagrees with local row".to_string(),
                    });
                } else if in_dirty || ((in_pending_legacy || is_post_m1) && !remote_changed) {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Chats,
                        entity_id: chat_id.clone(),
                        field: Some("title".to_string()),
                        reason: "proven unpublished chat rename".to_string(),
                    });
                } else if in_pending_legacy && remote_changed {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "chat".to_string(),
                        entity_id: chat_id.clone(),
                        reason: "legacy pending chat.rename conflicts with newer remote v2 edit".to_string(),
                    });
                } else {
                    conflicts.push(ConflictItem {
                        conflict_id: format!("chat:{chat_id}:title"),
                        kind: ConflictKind::AmbiguousFieldDifference,
                        domain: SyncDomain::Chats,
                        entity_id: chat_id.clone(),
                        field: Some("title".to_string()),
                        local_summary: ch.title.clone(),
                        remote_or_baseline_summary: remote_ch.title.clone().unwrap_or_default(),
                        requires_decision: true,
                        allowed_choices: vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ],
                    });
                }
            }
            if remote_ch.pinned != ch.pinned {
                let in_dirty = dirty.contains(&(
                    SyncDomain::Chats,
                    chat_id.clone(),
                    String::new(),
                    "pinned".to_string(),
                ));
                let is_covered_stale = !in_dirty
                    && base_ch.is_some_and(|bc| {
                        ch.updated_at <= bc.legacy_updated_at
                            && baseline.is_some_and(|b| {
                                b.is_observed_legacy_state(
                                    "chat",
                                    chat_id,
                                    "pinned",
                                    if ch.pinned { "1" } else { "0" },
                                    ch.updated_at,
                                    &ch.updated_by_device,
                                    local.local_device_id_hash.as_deref(),
                                )
                            })
                    });
                let is_post_m1 = !in_dirty
                    && same_owner
                    && base_ch.is_some_and(|bc| {
                        ch.updated_at > bc.legacy_updated_at
                            && base_max_ts.is_some_and(|m| ch.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &ch.updated_by_device)
                    });
                if is_covered_stale {
                    counts.stale_local_rows_covered_by_baseline += 1;
                } else if in_dirty || is_post_m1 {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Chats,
                        entity_id: chat_id.clone(),
                        field: Some("pinned".to_string()),
                        reason: "proven unpublished chat pin update".to_string(),
                    });
                } else {
                    conflicts.push(ConflictItem {
                        conflict_id: format!("chat:{chat_id}:pinned"),
                        kind: ConflictKind::AmbiguousFieldDifference,
                        domain: SyncDomain::Chats,
                        entity_id: chat_id.clone(),
                        field: Some("pinned".to_string()),
                        local_summary: ch.pinned.to_string(),
                        remote_or_baseline_summary: remote_ch.pinned.to_string(),
                        requires_decision: true,
                        allowed_choices: vec![
                            ConflictDecisionChoice::KeepRemoteOrBaseline,
                            ConflictDecisionChoice::KeepLocalAsNewEdit,
                        ],
                    });
                }
            }
            continue;
        }
        let tomb_ts = baseline.and_then(|b| b.tombstone_ts("chat", chat_id));
        let tombstoned = tomb_ts.is_some() || candidate_state.chats.contains_key(chat_id);
        if tombstoned {
            let chat_has_unobserved_msg = local.library.chat_messages.iter().any(|(msg_id, msg)| {
                if msg.chat_id != *chat_id {
                    return false;
                }
                let msg_observed = !pending.chat_message_adds.contains(msg_id)
                    && !dirty
                        .iter()
                        .any(|(d, eid, _, _)| *d == SyncDomain::ChatMessages && eid == msg_id)
                    && tomb_ts.is_none_or(|dts| msg.created_at <= dts)
                    && baseline.is_some_and(|b| {
                        b.is_observed_legacy_state(
                            "chat_message",
                            msg_id,
                            "exists",
                            "",
                            msg.created_at,
                            PRE_SYNC_DEVICE_SENTINEL,
                            local_hash,
                        )
                    });
                !msg_observed
            });
            let chat_row_proven_stale = if let Some(dts) = tomb_ts {
                ch.updated_at <= dts
                    && baseline.is_some_and(|b| {
                        b.is_observed_legacy_state(
                            "chat",
                            chat_id,
                            "exists",
                            "",
                            ch.updated_at,
                            &ch.updated_by_device,
                            local_hash,
                        )
                    })
            } else {
                // Deleted in v2 after baseline: require chat row matches/is observed in baseline!
                baseline
                    .and_then(|b| b.chats.get(chat_id))
                    .is_some_and(|bc| {
                        ch.updated_at <= bc.legacy_updated_at
                            && ch.title == bc.title
                            && ch.pinned == bc.pinned
                    })
            };
            let observed_stale = !pending.chat_creates.contains(chat_id)
                && !pending.chat_renames.contains(chat_id)
                && !chat_has_unobserved_msg
                && chat_row_proven_stale;
            if observed_stale {
                counts.stale_local_rows_covered_by_baseline += 1;
            } else {
                blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                    entity_kind: "chat".to_string(),
                    entity_id: chat_id.clone(),
                    reason: if chat_has_unobserved_msg {
                        "local chat is deleted in migrated library but contains unpublished or unobserved local chat message(s); preserve messages before resolving".to_string()
                    } else {
                        "local chat exists while deleted in migrated library and is not proven stale in baseline".to_string()
                    },
                });
            }
        } else {
            proven_edits.push(ProvenLocalEditSummary {
                domain: SyncDomain::Chats,
                entity_id: chat_id.clone(),
                field: None,
                reason: "unpublished local chat".to_string(),
            });
        }
    }
    for chat_id in candidate_proj.chats.keys() {
        if !local.library.chats.contains_key(chat_id) {
            match classify_local_delete(
                local,
                pending,
                baseline,
                candidate_state,
                baseline_writer,
                "chat",
                chat_id,
            ) {
                LocalDeleteDisposition::ProvenSafeToApply => {
                    proven_edits.push(ProvenLocalEditSummary {
                        domain: SyncDomain::Chats,
                        entity_id: chat_id.clone(),
                        field: Some("lifecycle".to_string()),
                        reason: "proven unpublished local chat deletion".to_string(),
                    });
                }
                LocalDeleteDisposition::Unverifiable(reason) => {
                    blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                        entity_kind: "chat".to_string(),
                        entity_id: chat_id.clone(),
                        reason,
                    });
                }
                LocalDeleteDisposition::None => {}
            }
        }
    }

    for (msg_id, msg) in &local.library.chat_messages {
        if let Some(remote_rec) = candidate_state.chat_messages.get(msg_id) {
            if remote_rec.chat_id != msg.chat_id
                || remote_rec.role != msg.role
                || remote_rec.content != msg.content
                || remote_rec.context != msg.context
                || remote_rec.metadata != msg.metadata
            {
                conflicts.push(ConflictItem {
                    conflict_id: format!("chat_message:{msg_id}:anchor"),
                    kind: ConflictKind::AnchorMismatch,
                    domain: SyncDomain::ChatMessages,
                    entity_id: msg_id.clone(),
                    field: Some("anchor".to_string()),
                    local_summary: format!("chat={} role={}", msg.chat_id, msg.role),
                    remote_or_baseline_summary: format!(
                        "chat={} role={}",
                        remote_rec.chat_id, remote_rec.role
                    ),
                    requires_decision: true,
                    allowed_choices: vec![],
                });
                continue;
            }
        }
        if candidate_proj.chat_messages.contains_key(msg_id) {
            continue;
        }
        let parent_book_suppressed = local
            .library
            .chats
            .get(&msg.chat_id)
            .is_some_and(|c| suppressed_book_set.contains(c.book_id.as_str()));
        if parent_book_suppressed {
            continue;
        }
        let msg_tomb_ts = baseline.and_then(|b| b.tombstone_ts("chat_message", msg_id));
        let parent_chat_tomb_ts = baseline.and_then(|b| b.tombstone_ts("chat", &msg.chat_id));
        let parent_chat_v2_deleted = candidate_state.chats.contains_key(&msg.chat_id)
            && !candidate_proj.chats.contains_key(&msg.chat_id);
        let tombstoned = msg_tomb_ts.is_some()
            || parent_chat_tomb_ts.is_some()
            || parent_chat_v2_deleted
            || candidate_state.chat_messages.contains_key(msg_id);
        if tombstoned {
            let observed_stale = !pending.chat_message_adds.contains(msg_id)
                && !dirty
                    .iter()
                    .any(|(d, eid, _, _)| *d == SyncDomain::ChatMessages && eid == msg_id)
                && msg_tomb_ts.is_none_or(|dts| msg.created_at <= dts)
                && parent_chat_tomb_ts.is_none_or(|dts| msg.created_at <= dts)
                && baseline.is_some_and(|b| {
                    b.is_observed_legacy_state(
                        "chat_message",
                        msg_id,
                        "exists",
                        "",
                        msg.created_at,
                        PRE_SYNC_DEVICE_SENTINEL,
                        local_hash,
                    )
                });
            if observed_stale {
                counts.stale_local_rows_covered_by_baseline += 1;
            } else {
                blockers.push(RecoveryBlocker::UnverifiableLegacyOperation {
                    entity_kind: "chat_message".to_string(),
                    entity_id: msg_id.clone(),
                    reason: "local chat message exists under a deleted chat or tombstone and is not proven stale in baseline".to_string(),
                });
            }
        } else {
            proven_edits.push(ProvenLocalEditSummary {
                domain: SyncDomain::ChatMessages,
                entity_id: msg_id.clone(),
                field: None,
                reason: "unpublished local chat message".to_string(),
            });
        }
    }

    Ok(())
}

fn choose_safe_book_target_path(
    book_id: &str,
    format: BookFormat,
    local_book: Option<&MaterializedBook>,
    disk_book_paths: &BTreeSet<String>,
    local_row_path_counts: &BTreeMap<String, usize>,
    occupied_book_paths: &mut BTreeSet<String>,
) -> String {
    let preferred = local_book
        .map(|b| b.file_path.as_str())
        .filter(|p| is_safe_book_rel_path(p))
        .filter(|p| {
            let key = canonical_rel_path_key(p);
            !disk_book_paths.contains(&key)
                && !occupied_book_paths.contains(&key)
                && local_row_path_counts.get(&key).copied().unwrap_or(0) <= 1
        });
    if let Some(pref) = preferred {
        occupied_book_paths.insert(canonical_rel_path_key(pref));
        pref.to_string()
    } else {
        let distinct =
            allocate_distinct_book_rel_path(book_id, format, occupied_book_paths, None);
        occupied_book_paths.insert(canonical_rel_path_key(&distinct));
        distinct
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_book_and_cover_copy_if_in_legacy(
    book_id: &str,
    bp: &crate::sync::merge::BookProjection,
    local_book: Option<&MaterializedBook>,
    legacy_inv: Option<&LegacySourceInventory>,
    disk_book_paths: &BTreeSet<String>,
    local_row_path_counts: &BTreeMap<String, usize>,
    occupied_book_paths: &mut BTreeSet<String>,
    planned: &mut Vec<PlannedAssetCopy>,
) {
    let Some(linv) = legacy_inv else {
        return;
    };
    let Some(lb) = linv.library.books.get(book_id) else {
        return;
    };
    if let VerifiedAssetState::Verified {
        content_ref,
        rel_path: Some(src_rel),
        ..
    } = &lb.file_asset
    {
        if *content_ref == bp.file_ref {
            let target_rel = choose_safe_book_target_path(
                book_id,
                bp.format,
                local_book,
                disk_book_paths,
                local_row_path_counts,
                occupied_book_paths,
            );
            planned.push(PlannedAssetCopy::BookFromLegacy {
                book_id: book_id.to_string(),
                source_rel_path: src_rel.clone(),
                target_rel_path: target_rel,
                content_ref: content_ref.clone(),
            });
        }
    }
    plan_cover_copy_if_in_legacy(book_id, bp.cover_ref.as_ref(), Some(linv), planned);
}

fn plan_cover_copy_if_in_legacy(
    book_id: &str,
    expected_cover: Option<&ContentRef>,
    legacy_inv: Option<&LegacySourceInventory>,
    planned: &mut Vec<PlannedAssetCopy>,
) {
    let (Some(expected), Some(linv)) = (expected_cover, legacy_inv) else {
        return;
    };
    let Some(lb) = linv.library.books.get(book_id) else {
        return;
    };
    if let Some(VerifiedAssetState::Verified {
        content_ref,
        rel_path,
        inline_bytes,
    }) = &lb.cover_asset
    {
        if content_ref == expected {
            let already = planned.iter().any(|p| {
                matches!(p, PlannedAssetCopy::CoverFromLegacy { book_id: id, .. } if id == book_id)
            });
            if !already {
                planned.push(PlannedAssetCopy::CoverFromLegacy {
                    book_id: book_id.to_string(),
                    source_rel_path: rel_path.clone(),
                    inline_bytes: inline_bytes.clone(),
                    content_ref: content_ref.clone(),
                });
            }
        }
    }
}

/// Output of applying proven unpublished local edits and explicit conflict
/// decisions onto `state`, including every dirty revision to persist so M3b
/// publishes them cleanly.
#[derive(Debug, Default)]
pub(crate) struct LayeredLocalEditsOutcome {
    pub final_counter: u64,
    pub dirty_fields: Vec<(SyncDomain, String, String, String, AuthoringPair, VersionVector)>,
    pub review_deltas: Vec<(String, u64)>,
}

/// Layer proven unpublished local edits and explicit conflict decisions onto
/// `state` without minting fresh versions for stale rows already covered by
/// `baseline` or already identical to `state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DestinationIsolationReport {
    pub safe: bool,
    pub foreign_library_ids: Vec<String>,
    pub reason: Option<String>,
}

fn is_foreign_destination_provably_data_free_on(
    conn: &Connection,
    provider: &str,
    account_id: &str,
    library_id: &str,
    empty_state_digest: &str,
    has_any_single_library_history: bool,
) -> RecoveryResult<bool> {
    let has_staged: bool = conn.query_row(
        "SELECT
            EXISTS(SELECT 1 FROM sync_staged_generations WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3)
            OR EXISTS(SELECT 1 FROM sync_staged_objects WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3)
            OR EXISTS(SELECT 1 FROM sync_staged_revisions WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3)",
        params![provider, account_id, library_id],
        |r| r.get(0),
    )?;
    if has_staged {
        return Ok(false);
    }

    let has_remote_or_transfer_state: bool = conn.query_row(
        "SELECT
            EXISTS(SELECT 1 FROM sync_known_remote_blobs WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3)
            OR EXISTS(SELECT 1 FROM sync_writer_receive_state WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3)
            OR EXISTS(SELECT 1 FROM sync_download_queue WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3)",
        params![provider, account_id, library_id],
        |r| r.get(0),
    )?;
    if has_remote_or_transfer_state {
        return Ok(false);
    }

    let has_non_self_receipt: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_writer_manifest_receipts
            WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
              AND receipt_kind != 'self_confirmed'
        )",
        params![provider, account_id, library_id],
        |r| r.get(0),
    )?;
    if has_non_self_receipt {
        return Ok(false);
    }

    let has_non_completed_run: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_recovery_runs
            WHERE scenario != 'legacy_local_copy_back'
              AND provider = ?1 AND account_id = ?2 AND library_id = ?3
              AND phase IN ('db_committed', 'publishing', 'rolling_back', 'cancelled', 'failed')
        )",
        params![provider, account_id, library_id],
        |r| r.get(0),
    )?;
    if has_non_completed_run {
        return Ok(false);
    }

    let dest_row: Option<(String, i64, Option<String>)> = conn
        .query_row(
            "SELECT status, is_active, last_synced_state_digest
             FROM sync_destinations
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
            params![provider, account_id, library_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((status, is_active, digest)) = dest_row {
        if let Some(ref d) = digest {
            if d != empty_state_digest {
                return Ok(false);
            }
        }
        if has_any_single_library_history && (status != "disconnected" || is_active != 0) {
            return Ok(false);
        }
    }

    let parsed_lib_id = match LibraryId::parse(library_id) {
        Ok(id) => id,
        Err(_) => return Ok(false),
    };

    let mut confirmed_gen_by_writer: BTreeMap<String, i64> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT writer_id, last_allocated_generation, last_confirmed_generation,
                    last_confirmed_manifest_key, last_confirmed_manifest_bytes
             FROM sync_destination_writers
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        )?;
        let rows = stmt
            .query_map(params![provider, account_id, library_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<Vec<u8>>>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (writer_raw, alloc_gen, conf_gen, manifest_key_opt, manifest_bytes_opt) in rows {
            if alloc_gen != conf_gen || conf_gen < 0 {
                return Ok(false);
            }
            if conf_gen > 0 {
                let Ok(wid) = WriterId::parse(&writer_raw) else {
                    return Ok(false);
                };
                let Some(key_raw) = manifest_key_opt else {
                    return Ok(false);
                };
                let Ok(key) = ObjectKey::parse(&key_raw) else {
                    return Ok(false);
                };
                let Some(bytes) = manifest_bytes_opt else {
                    return Ok(false);
                };
                let Ok(manifest) = decode_manifest(&parsed_lib_id, Some(wid), &key, &bytes) else {
                    return Ok(false);
                };
                if manifest.generation != conf_gen as u64
                    || !manifest.chunks.all_refs().is_empty()
                    || !manifest.blobs.is_empty()
                {
                    return Ok(false);
                }
            }
            confirmed_gen_by_writer.insert(writer_raw, conf_gen);
        }
    }

    // Every `'self_confirmed'` receipt must belong to a verified empty writer
    // generation recorded above; otherwise ownership/emptiness is unprovable.
    {
        let mut stmt = conn.prepare(
            "SELECT writer_id, generation
             FROM sync_writer_manifest_receipts
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND receipt_kind = 'self_confirmed'",
        )?;
        let receipts = stmt
            .query_map(params![provider, account_id, library_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (writer_raw, gen_val) in receipts {
            let Some(&max_empty_gen) = confirmed_gen_by_writer.get(&writer_raw) else {
                return Ok(false);
            };
            if gen_val <= 0 || gen_val > max_empty_gen {
                return Ok(false);
            }
        }
    }

    Ok(true)
}

/// Fail-closed isolation check for Quill's single-library local sync history
/// tables (`sync_books`..`sync_chat_messages`, `sync_dirty_revisions`, and
/// non-local `sync_migration_baselines`).
///
/// Guarantees a different `(provider, account_id, library_id)` — including a
/// different account sharing the same `library_id` — NEVER receives hidden
/// deleted notes, tombstones, dirty edits, or foreign causal clocks, and NEVER
/// drops another destination's history to make a switch pass.
///
/// Empty `sync_dirty_revisions` and the most recent `sync_destinations` row
/// alone NEVER prove isolation: every foreign destination in SQLite must be
/// mathematically proven data-free (zero staged work, zero blobs/downloads/
/// received peers, zero non-completed runs, zero non-local baselines, empty
/// confirmed manifests), and any retained single-library history must be
/// provably owned by `target`.
pub(crate) fn check_destination_isolation_on(
    conn: &Connection,
    target: &DestinationKey,
) -> RecoveryResult<DestinationIsolationReport> {
    let has_replica_rows: bool = conn.query_row(
        "SELECT
            EXISTS(SELECT 1 FROM sync_books)
            OR EXISTS(SELECT 1 FROM sync_reading_states)
            OR EXISTS(SELECT 1 FROM sync_highlights)
            OR EXISTS(SELECT 1 FROM sync_bookmarks)
            OR EXISTS(SELECT 1 FROM sync_vocab_words)
            OR EXISTS(SELECT 1 FROM sync_collections)
            OR EXISTS(SELECT 1 FROM sync_collection_memberships)
            OR EXISTS(SELECT 1 FROM sync_chats)
            OR EXISTS(SELECT 1 FROM sync_chat_messages)",
        [],
        |r| r.get(0),
    )?;
    let has_dirty_revisions: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_dirty_revisions)",
        [],
        |r| r.get(0),
    )?;
    let has_any_single_library_history = has_replica_rows || has_dirty_revisions;

    let target_tuple = (
        target.provider.clone(),
        target.account_id.clone(),
        target.library_id.as_str().to_string(),
    );

    let mut blocking_library_ids: Vec<String> = Vec::new();
    let mut blocked_reason: Option<String> = None;
    let mut push_lib = |lib: &str| {
        if !blocking_library_ids.iter().any(|existing| existing == lib) {
            blocking_library_ids.push(lib.to_string());
        }
    };

    // 1. Every non-local migration baseline must belong provably to `target`!
    {
        let mut stmt = conn.prepare(
            "SELECT library_id, applied_run_id
             FROM sync_migration_baselines
             WHERE origin_kind != 'local_copy_back'",
        )?;
        let baselines = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (bl_lib_id, run_id) in baselines {
            let run_owner: Option<(Option<String>, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT provider, account_id, library_id
                     FROM sync_recovery_runs
                     WHERE run_id = ?1",
                    params![run_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let owned_by_target = match run_owner {
                Some((Some(p), Some(a), Some(l))) => {
                    bl_lib_id == target.library_id.as_str() && (p, a, l) == target_tuple
                }
                _ => false,
            };
            if !owned_by_target {
                push_lib(&bl_lib_id);
                if blocked_reason.is_none() {
                    blocked_reason = Some(
                        "retained migration baseline belongs to another library/account or cannot be verified"
                            .to_string(),
                    );
                }
            }
        }
    }

    // 2. Gather EVERY `(provider, account_id, library_id)` across all
    //    destination-scoped tables so no stale or non-latest owner is missed.
    let mut all_dests: BTreeSet<(String, String, String)> = BTreeSet::new();
    let dest_queries = [
        "SELECT DISTINCT provider, account_id, library_id FROM sync_destinations",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_destination_writers",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_writer_manifest_receipts",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_known_remote_blobs",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_staged_generations",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_staged_objects",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_staged_revisions",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_writer_receive_state",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_download_queue",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_reconcile_state",
        "SELECT DISTINCT provider, account_id, library_id FROM sync_recovery_runs
         WHERE scenario != 'legacy_local_copy_back'
           AND provider IS NOT NULL AND account_id IS NOT NULL AND library_id IS NOT NULL
           AND phase IN ('db_committed', 'publishing', 'completed', 'rolling_back', 'cancelled', 'failed')",
    ];
    for sql in dest_queries {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for row in rows {
            all_dests.insert(row);
        }
    }

    let empty_state_digest =
        compute_state_fingerprint(&ReplicaState::default())?.as_prefixed_str();

    for (p, a, l) in &all_dests {
        if (p.as_str(), a.as_str(), l.as_str())
            == (
                target_tuple.0.as_str(),
                target_tuple.1.as_str(),
                target_tuple.2.as_str(),
            )
        {
            continue;
        }
        if !is_foreign_destination_provably_data_free_on(
            conn,
            p,
            a,
            l,
            &empty_state_digest,
            has_any_single_library_history,
        )? {
            push_lib(l);
            if blocked_reason.is_none() {
                blocked_reason = Some(
                    "local single-library sync history or transfer state belongs to another library or account"
                        .to_string(),
                );
            }
        }
    }

    // 3. Any retained single-library history (or non-inactive capture state with
    //    no destination owner at all) MUST have positive, unambiguous ownership
    //    evidence for `target` (never unowned/orphaned rows, and when multiple
    //    previously empty destinations exist, the latest committed setup run
    //    and destination timestamps must positively identify `target` as owner!).
    let capture_not_inactive: bool = conn
        .query_row(
            "SELECT capture_state != 'inactive' FROM sync_local_state WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if has_any_single_library_history {
        let target_dest_row: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT status, is_active, updated_at
                 FROM sync_destinations
                 WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
                params![target.provider, target.account_id, target.library_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((_target_status, _target_active, target_updated_at)) = target_dest_row else {
            if blocked_reason.is_none() {
                blocked_reason = Some(
                    "local single-library sync history cannot be proved isolated for this destination"
                        .to_string(),
                );
            }
            let safe = blocked_reason.is_none();
            return Ok(DestinationIsolationReport {
                safe,
                foreign_library_ids: blocking_library_ids,
                reason: blocked_reason,
            });
        };

        // When more than one destination exists in SQLite (e.g., two previously
        // empty disconnected destinations B then A followed by offline capture),
        // require POSITIVE, unambiguous committed-setup ownership for `target`:
        // 1. The last eligible committed setup run in `sync_recovery_runs` by
        //    strict append-only insertion order (`ORDER BY rowid DESC`) MUST
        //    exist and match `target` regardless of wall-clock skew, AND
        // 2. No foreign destination in `sync_destinations` may be active or
        //    have a strictly newer `updated_at` timestamp than `target`
        //    (failing closed on conflicting evidence).
        if all_dests.len() > 1 {
            let latest_committed_run: Option<(String, String, String)> = conn
                .query_row(
                    "SELECT provider, account_id, library_id
                     FROM sync_recovery_runs
                     WHERE scenario != 'legacy_local_copy_back'
                       AND provider IS NOT NULL
                       AND account_id IS NOT NULL
                       AND library_id IS NOT NULL
                       AND phase IN ('db_committed', 'publishing', 'completed', 'rolling_back', 'cancelled', 'failed')
                     ORDER BY rowid DESC
                     LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            match latest_committed_run {
                Some((rp, ra, rl))
                    if (rp.as_str(), ra.as_str(), rl.as_str())
                        == (
                            target_tuple.0.as_str(),
                            target_tuple.1.as_str(),
                            target_tuple.2.as_str(),
                        ) => {}
                Some((_, _, rl)) => {
                    push_lib(&rl);
                    if blocked_reason.is_none() {
                        blocked_reason = Some(
                            "local capture history belongs to a more recently committed destination"
                                .to_string(),
                        );
                    }
                }
                None => {
                    for (p, a, l) in &all_dests {
                        if (p.as_str(), a.as_str(), l.as_str())
                            != (
                                target_tuple.0.as_str(),
                                target_tuple.1.as_str(),
                                target_tuple.2.as_str(),
                            )
                        {
                            push_lib(l);
                        }
                    }
                    if blocked_reason.is_none() {
                        blocked_reason = Some(
                            "multiple prior destinations exist without committed setup ownership proof"
                                .to_string(),
                        );
                    }
                }
            }

            let newer_or_active_foreign: Option<String> = conn
                .query_row(
                    "SELECT library_id
                     FROM sync_destinations
                     WHERE NOT (provider = ?1 AND account_id = ?2 AND library_id = ?3)
                       AND (is_active != 0 OR updated_at > ?4)
                     ORDER BY is_active DESC, updated_at DESC
                     LIMIT 1",
                    params![
                        target.provider,
                        target.account_id,
                        target.library_id.as_str(),
                        target_updated_at,
                    ],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(foreign_lib) = newer_or_active_foreign {
                push_lib(&foreign_lib);
                if blocked_reason.is_none() {
                    blocked_reason = Some(
                        "another destination was active or updated more recently than this target"
                            .to_string(),
                    );
                }
            }
        }
    } else if capture_not_inactive && all_dests.is_empty() && blocked_reason.is_none() {
        blocked_reason = Some(
            "local sync capture state has no verifiable destination owner".to_string(),
        );
    }

    let safe = blocked_reason.is_none();
    Ok(DestinationIsolationReport {
        safe,
        foreign_library_ids: blocking_library_ids,
        reason: blocked_reason,
    })
}

/// Returns `true` ONLY when this local library is ALREADY a provable, isolated
/// v2 member of `target` that never established or joined a remote migration
/// baseline (for example, a device returning to its own `empty_destination`
/// library after Disconnect even though legacy SQLite `updated_by_device`
/// columns remain on book rows).
///
/// Fails closed (`false`) for unmigrated legacy devices, local-copy-back-only
/// devices, destinations with any stored non-local migration baseline or
/// baseline-bearing recovery run, cross-destination switches, and remote trees
/// whose writers do not corroborate this device's prior non-baseline membership.
fn is_existing_non_baseline_v2_member_on(
    conn: &Connection,
    target: &DestinationKey,
    local: &LocalInventory,
    remote_writer_ids: &BTreeSet<WriterId>,
    destination_isolation_safe: bool,
) -> RecoveryResult<bool> {
    if !destination_isolation_safe {
        return Ok(false);
    }
    let Some(local_sync) = local.local_sync_state.as_ref() else {
        return Ok(false);
    };
    if local_sync.capture_state == CaptureState::Inactive {
        return Ok(false);
    }
    let has_target_dest: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_destinations
            WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
        )",
        params![target.provider, target.account_id, target.library_id.as_str()],
        |r| r.get(0),
    )?;
    if !has_target_dest {
        return Ok(false);
    }
    let has_non_local_baseline: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_migration_baselines
            WHERE origin_kind != 'local_copy_back' AND library_id = ?1
        )",
        params![target.library_id.as_str()],
        |r| r.get(0),
    )?;
    if has_non_local_baseline {
        return Ok(false);
    }
    let has_baseline_run: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_recovery_runs
            WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
              AND (scenario = 'legacy_migrate_to_v2' OR baseline_id IS NOT NULL)
              AND phase IN ('db_committed', 'publishing', 'completed', 'rolling_back', 'cancelled', 'failed')
        )",
        params![target.provider, target.account_id, target.library_id.as_str()],
        |r| r.get(0),
    )?;
    if has_baseline_run {
        return Ok(false);
    }

    let has_committed_empty_dest_run: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_recovery_runs
            WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
              AND scenario = 'empty_destination'
              AND baseline_id IS NULL
              AND phase IN ('db_committed', 'publishing', 'completed', 'cancelled', 'failed')
        )",
        params![target.provider, target.account_id, target.library_id.as_str()],
        |r| r.get(0),
    )?;
    let has_committed_non_baseline_join_run: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_recovery_runs
            WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
              AND scenario = 'join_existing_v2'
              AND baseline_id IS NULL
              AND phase IN ('db_committed', 'publishing', 'completed', 'cancelled', 'failed')
        )",
        params![target.provider, target.account_id, target.library_id.as_str()],
        |r| r.get(0),
    )?;
    if !has_committed_empty_dest_run && !has_committed_non_baseline_join_run {
        return Ok(false);
    }

    let mut local_writer_in_remote = remote_writer_ids.contains(&local_sync.writer_id);
    let mut has_confirmed_writer_for_target = false;
    {
        let mut stmt = conn.prepare(
            "SELECT writer_id, last_confirmed_generation
             FROM sync_destination_writers
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3",
        )?;
        let rows = stmt
            .query_map(
                params![target.provider, target.account_id, target.library_id.as_str()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for (writer_raw, confirmed_gen) in rows {
            if confirmed_gen > 0 {
                has_confirmed_writer_for_target = true;
                if let Ok(wid) = WriterId::parse(&writer_raw) {
                    if remote_writer_ids.contains(&wid) {
                        local_writer_in_remote = true;
                    }
                }
            }
        }
    }

    // Require our own writer in the remote tree whenever this device created
    // `target` via `empty_destination` or already confirmed a local writer for
    // `target` (never weakened even if a later `join_existing_v2` run exists).
    if has_committed_empty_dest_run || has_confirmed_writer_for_target {
        return Ok(local_writer_in_remote);
    }

    // Join-only peer with no confirmed local writer yet: corroborate continuity
    // with the original remote library either via our own writer already
    // appearing remotely or via overlap between `remote_writer_ids` and a
    // previously received/referenced peer writer for `target`. Fail closed when
    // no writer overlaps (for example, an unrelated replacement tree under the
    // same library ID).
    if local_writer_in_remote {
        return Ok(true);
    }

    let mut known_peer_writers: BTreeSet<WriterId> =
        super::baseline::collect_referenced_writers(&local.replica_state)
            .into_iter()
            .filter(|w| *w != local_sync.writer_id)
            .collect();
    {
        let mut stmt = conn.prepare(
            "SELECT writer_id
             FROM sync_writer_receive_state
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND last_applied_generation > 0",
        )?;
        let rows = stmt
            .query_map(
                params![target.provider, target.account_id, target.library_id.as_str()],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for writer_raw in rows {
            if let Ok(wid) = WriterId::parse(&writer_raw) {
                if wid != local_sync.writer_id {
                    known_peer_writers.insert(wid);
                }
            }
        }
    }

    Ok(known_peer_writers
        .iter()
        .any(|w| remote_writer_ids.contains(w)))
}

pub(crate) fn apply_classified_local_edits_to_state(
    state: &mut ReplicaState,
    local: &LocalInventory,
    baseline: Option<&MigrationBaseline>,
    suppressed_books: &[String],
    decisions: &BTreeMap<String, ConflictDecisionChoice>,
    writer_id: WriterId,
    mut counter: u64,
) -> RecoveryResult<LayeredLocalEditsOutcome> {
    let mut alloc = || -> RecoveryResult<AuthoringPair> {
        counter = counter
            .checked_add(1)
            .ok_or_else(|| RecoveryError::CorruptState("sync counter overflow".into()))?;
        AuthoringPair::new(writer_id, counter).map_err(RecoveryError::Merge)
    };

    let mut dirty_fields = Vec::new();
    let mut review_deltas = Vec::new();
    let suppressed_book_set: BTreeSet<&str> = suppressed_books.iter().map(String::as_str).collect();
    let local_already_v2 = local
        .local_sync_state
        .as_ref()
        .is_some_and(|s| s.capture_state != CaptureState::Inactive);
    let pending = if local_already_v2 {
        PendingEventIndex::default()
    } else {
        index_pending_events(&local.pending_events)
    };
    let dirty_idx = index_dirty_revisions(&local.dirty_revisions);
    let base_max_ts = baseline.and_then(baseline_max_legacy_ts);
    let baseline_writer = baseline
        .map(MigrationBaseline::parsed_baseline_writer_id)
        .transpose()?;

    // Snapshot projection BEFORE layering so decisions refer to exact bases.
    let initial_proj = state.project();
    let initial_state_for_delete_checks = state.clone();

    // 1. Books & reading states
    for (book_id, local_book) in &local.library.books {
        if suppressed_book_set.contains(book_id.as_str()) {
            continue;
        }
        validate_entity_id("book", book_id)?;

        // Handle delete-vs-local-edit decision on a tombstoned/deleted book.
        let del_conflict_id = format!("book:{book_id}:deleted_vs_local_edit");
        if let Some(&choice) = decisions.get(&del_conflict_id) {
            if choice == ConflictDecisionChoice::KeepRemoteOrBaseline {
                continue;
            }
        }

        if !state.books.contains_key(book_id) {
            // Brand-new local-only book -> author under local writer!
            let Some(fmt) = local_book.format else {
                continue;
            };
            let Some(file_ref) = local_book.file_asset.content_ref().cloned() else {
                continue;
            };
            let cover_ref = local_book
                .cover_asset
                .as_ref()
                .and_then(VerifiedAssetState::content_ref)
                .cloned();
            let lc = alloc()?;
            let t_a = alloc()?;
            let a_a = alloc()?;
            let d_a = alloc()?;
            let g_a = alloc()?;
            let rs_a = alloc()?;
            let pos = local_book.normalized_reading_position()?;

            let rec = BookRecord {
                id: book_id.clone(),
                format: fmt,
                file_ref,
                cover_ref,
                created_at: local_book.created_at,
                lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                title: reg_from_one(local_book.title.clone(), t_a)?,
                author: reg_from_one(local_book.author.clone(), a_a)?,
                description: reg_from_one(local_book.description.clone(), d_a)?,
                genre: reg_from_one(local_book.genre.clone(), g_a)?,
            };
            state.books.insert(book_id.clone(), rec);
            state.reading_states.insert(
                book_id.clone(),
                ReadingStateRecord::new(book_id.clone(), reg_from_one(pos, rs_a)?)?,
            );
            for (dom, field, author) in [
                (SyncDomain::Books, "lifecycle", lc),
                (SyncDomain::Books, "title", t_a),
                (SyncDomain::Books, "author", a_a),
                (SyncDomain::Books, "description", d_a),
                (SyncDomain::Books, "genre", g_a),
                (SyncDomain::ReadingStates, "position", rs_a),
            ] {
                dirty_fields.push((
                    dom,
                    book_id.clone(),
                    String::new(),
                    field.to_string(),
                    author,
                    VersionVector::new(),
                ));
            }
            continue;
        }

        // Handle an M2-deleted book record present in `state.books` but absent
        // from `initial_proj.books`! Only resurrect when explicitly approved via
        // `KeepLocalAsNewEdit`.
        if !initial_proj.books.contains_key(book_id) {
            if decisions.get(&del_conflict_id)
                == Some(&ConflictDecisionChoice::KeepLocalAsNewEdit)
            {
                let pos = local_book.normalized_reading_position()?;
                if let Some(book_rec) = state.books.get_mut(book_id) {
                    let lc_sup = book_rec.lifecycle.supersedes_all();
                    let lc_a = alloc()?;
                    reg_merge_one(
                        &mut book_rec.lifecycle,
                        LifecycleState::alive(),
                        lc_a,
                        lc_sup.clone(),
                    )?;
                    let t_sup = book_rec.title.supersedes_all();
                    let t_a = alloc()?;
                    reg_merge_one(
                        &mut book_rec.title,
                        local_book.title.clone(),
                        t_a,
                        t_sup.clone(),
                    )?;
                    let a_sup = book_rec.author.supersedes_all();
                    let a_a = alloc()?;
                    reg_merge_one(
                        &mut book_rec.author,
                        local_book.author.clone(),
                        a_a,
                        a_sup.clone(),
                    )?;
                    let d_sup = book_rec.description.supersedes_all();
                    let d_a = alloc()?;
                    reg_merge_one(
                        &mut book_rec.description,
                        local_book.description.clone(),
                        d_a,
                        d_sup.clone(),
                    )?;
                    let g_sup = book_rec.genre.supersedes_all();
                    let g_a = alloc()?;
                    reg_merge_one(
                        &mut book_rec.genre,
                        local_book.genre.clone(),
                        g_a,
                        g_sup.clone(),
                    )?;
                    for (field, a, sup) in [
                        ("lifecycle", lc_a, lc_sup),
                        ("title", t_a, t_sup),
                        ("author", a_a, a_sup),
                        ("description", d_a, d_sup),
                        ("genre", g_a, g_sup),
                    ] {
                        dirty_fields.push((
                            SyncDomain::Books,
                            book_id.clone(),
                            String::new(),
                            field.to_string(),
                            a,
                            sup,
                        ));
                    }
                }
                let rs_rec = state
                    .reading_states
                    .entry(book_id.clone())
                    .or_insert_with(|| ReadingStateRecord {
                        book_id: book_id.clone(),
                        position: FieldRegister::new(),
                    });
                let rs_sup = rs_rec.position.supersedes_all();
                let rs_a = alloc()?;
                reg_merge_one(&mut rs_rec.position, pos, rs_a, rs_sup.clone())?;
                dirty_fields.push((
                    SyncDomain::ReadingStates,
                    book_id.clone(),
                    String::new(),
                    "position".to_string(),
                    rs_a,
                    rs_sup,
                ));
            }
            continue;
        }

        // Existing book in `state`: check reading position & metadata edits.
        let base_book = baseline.and_then(|b| b.books.get(book_id));
        let same_book_owner = base_book.is_some_and(|bb| {
            is_same_device_post_m1_owner(
                local,
                baseline,
                bb.legacy_updated_by_device_hash.as_deref(),
            )
        });
        let local_pos = local_book.normalized_reading_position()?;
        let remote_pos = initial_proj
            .reading_states
            .get(book_id)
            .and_then(|r| r.projected.as_ref());

        if remote_pos != Some(&local_pos) {
            let cid = format!("book:{book_id}:reading_state");
            let decision = decisions.get(&cid).copied();
            let base_pos = base_book.and_then(|bb| bb.reading_position.to_position().ok());
            let pending_status =
                pending.classify_book_reading_edit(book_id, local_book, local, baseline);
            let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
            let in_dirty = dirty_idx.contains(&(
                SyncDomain::ReadingStates,
                book_id.clone(),
                String::new(),
                "position".to_string(),
            ));
            let in_pending = in_pending_legacy || in_dirty;
            let local_pos_canon = canonical_reading_position_value(
                &local_book.status_raw,
                local_book.progress,
                local_book.current_cfi.as_deref(),
            );
            let is_covered_stale = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && (base_pos.as_ref() == Some(&local_pos)
                    || base_book.is_some_and(|bb| {
                        local_book.updated_at < bb.legacy_updated_at
                            && baseline.is_some_and(|b| {
                                b.is_observed_legacy_state(
                                    "book",
                                    book_id,
                                    "reading_state",
                                    &local_pos_canon,
                                    local_book.updated_at,
                                    &local_book.updated_by_device,
                                    local.local_device_id_hash.as_deref(),
                                )
                            })
                    }));
            let is_post_m1_clean = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && !is_covered_stale
                && same_book_owner
                && base_book.is_some_and(|bb| {
                    local_book.updated_at > bb.legacy_updated_at
                        && base_max_ts.is_some_and(|m| local_book.updated_at > m)
                        && is_local_device_or_post_m1_stamp(local, &local_book.updated_by_device)
                })
                && base_pos.as_ref() == remote_pos;

            enum ApplyCausalMode {
                SupersedeAll,
                ConcurrentSupersedeBaseline,
                ConcurrentWithAllExisting,
            }
            let apply_mode = match decision {
                Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => None,
                Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => {
                    Some(ApplyCausalMode::SupersedeAll)
                }
                Some(ConflictDecisionChoice::KeepBothAsConflict) => {
                    if base_pos.as_ref() == remote_pos || base_book.is_none() {
                        Some(ApplyCausalMode::ConcurrentWithAllExisting)
                    } else {
                        Some(ApplyCausalMode::ConcurrentSupersedeBaseline)
                    }
                }
                None if in_pending => {
                    if base_pos.as_ref() == remote_pos {
                        Some(ApplyCausalMode::SupersedeAll)
                    } else {
                        Some(ApplyCausalMode::ConcurrentSupersedeBaseline)
                    }
                }
                None if is_post_m1_clean => Some(ApplyCausalMode::SupersedeAll),
                None => None,
            };
            if let Some(mode) = apply_mode {
                let rs_rec = state
                    .reading_states
                    .entry(book_id.clone())
                    .or_insert_with(|| ReadingStateRecord {
                        book_id: book_id.clone(),
                        position: FieldRegister::new(),
                    });
                let supersedes = match mode {
                    ApplyCausalMode::SupersedeAll => rs_rec.position.supersedes_all(),
                    ApplyCausalMode::ConcurrentSupersedeBaseline => baseline_author_vv(
                        baseline_writer,
                        base_book.map(|bb| bb.reading_state_counter as u64),
                    ),
                    ApplyCausalMode::ConcurrentWithAllExisting => VersionVector::new(),
                };
                let author = alloc()?;
                reg_merge_one(&mut rs_rec.position, local_pos, author, supersedes.clone())?;
                dirty_fields.push((
                    SyncDomain::ReadingStates,
                    book_id.clone(),
                    String::new(),
                    "position".to_string(),
                    author,
                    supersedes,
                ));
            }
        }

        // Metadata fields (title, author, description, genre)
        let Some(book_rec) = state.books.get_mut(book_id) else {
            continue;
        };
        let remote_bp = initial_proj.books.get(book_id);
        let apply_meta = |field: &str,
                          local_val: &str,
                          same_as_remote: bool,
                          same_as_base: bool,
                          remote_changed_since_base: bool|
         -> bool {
            if same_as_remote {
                return false;
            }
            let cid = format!("book:{book_id}:{field}");
            if let Some(&choice) = decisions.get(&cid) {
                return choice == ConflictDecisionChoice::KeepLocalAsNewEdit;
            }
            if same_as_base {
                return false;
            }
            let pending_status = pending.classify_book_meta_edit(
                book_id,
                field,
                local_val,
                local_book,
                local,
                baseline,
            );
            let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
            let in_dirty = dirty_idx.contains(&(
                SyncDomain::Books,
                book_id.clone(),
                String::new(),
                field.to_string(),
            ));
            let in_pending = in_pending_legacy || in_dirty;
            let is_covered_stale = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && base_book.is_some_and(|bb| {
                    local_book.updated_at < bb.legacy_updated_at
                        && baseline.is_some_and(|b| {
                            b.is_observed_legacy_state(
                                "book",
                                book_id,
                                field,
                                local_val,
                                local_book.updated_at,
                                &local_book.updated_by_device,
                                local.local_device_id_hash.as_deref(),
                            )
                        })
                });
            let is_post_m1 = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && !is_covered_stale
                && same_book_owner
                && base_book.is_some_and(|bb| {
                    local_book.updated_at > bb.legacy_updated_at
                        && base_max_ts.is_some_and(|m| local_book.updated_at > m)
                        && is_local_device_or_post_m1_stamp(local, &local_book.updated_by_device)
                });
            in_dirty || ((in_pending_legacy || is_post_m1) && !remote_changed_since_base)
        };

        if apply_meta(
            "title",
            &local_book.title,
            remote_bp.and_then(|b| b.title.as_deref()) == Some(local_book.title.as_str()),
            base_book.map(|b| b.title.as_str()) == Some(local_book.title.as_str()),
            base_book.map(|b| b.title.as_str()) != remote_bp.and_then(|b| b.title.as_deref()),
        ) {
            let sup = book_rec.title.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut book_rec.title, local_book.title.clone(), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Books,
                book_id.clone(),
                String::new(),
                "title".to_string(),
                a,
                sup,
            ));
        }
        if apply_meta(
            "author",
            &local_book.author,
            remote_bp.and_then(|b| b.author.as_deref()) == Some(local_book.author.as_str()),
            base_book.map(|b| b.author.as_str()) == Some(local_book.author.as_str()),
            base_book.map(|b| b.author.as_str()) != remote_bp.and_then(|b| b.author.as_deref()),
        ) {
            let sup = book_rec.author.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut book_rec.author, local_book.author.clone(), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Books,
                book_id.clone(),
                String::new(),
                "author".to_string(),
                a,
                sup,
            ));
        }
        if apply_meta(
            "description",
            local_book.description.as_deref().unwrap_or(""),
            remote_bp.and_then(|b| b.description.as_ref()) == local_book.description.as_ref(),
            base_book.map(|b| b.description.as_ref()) == Some(local_book.description.as_ref()),
            base_book.map(|b| b.description.as_ref())
                != Some(remote_bp.and_then(|b| b.description.as_ref())),
        ) {
            let sup = book_rec.description.supersedes_all();
            let a = alloc()?;
            reg_merge_one(
                &mut book_rec.description,
                local_book.description.clone(),
                a,
                sup.clone(),
            )?;
            dirty_fields.push((
                SyncDomain::Books,
                book_id.clone(),
                String::new(),
                "description".to_string(),
                a,
                sup,
            ));
        }
        if apply_meta(
            "genre",
            local_book.genre.as_deref().unwrap_or(""),
            remote_bp.and_then(|b| b.genre.as_ref()) == local_book.genre.as_ref(),
            base_book.map(|b| b.genre.as_ref()) == Some(local_book.genre.as_ref()),
            base_book.map(|b| b.genre.as_ref()) != Some(remote_bp.and_then(|b| b.genre.as_ref())),
        ) {
            let sup = book_rec.genre.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut book_rec.genre, local_book.genre.clone(), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Books,
                book_id.clone(),
                String::new(),
                "genre".to_string(),
                a,
                sup,
            ));
        }
    }

    // Apply ALL proven unpublished local book deletions (both `_pending_publish`
    // and proven newer `_tombstones`) against currently-alive books, performing
    // the full M2 cascade matching `ReplicaWriter::delete_book`. Idempotent on
    // repeat joins: already-deleted books mint ZERO versions!
    let alive_books_to_delete: Vec<String> = initial_proj
        .books
        .keys()
        .filter(|book_id| {
            !local.library.books.contains_key(*book_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "book",
                    book_id,
                )
        })
        .cloned()
        .collect();
    for book_id in &alive_books_to_delete {
        if let Some(book_rec) = state.books.get_mut(book_id) {
            let rs_opt = state.reading_states.get(book_id);
            let covered = book_rec.covered_fields(rs_opt);
            let sup = book_rec.lifecycle.supersedes_all();
            let a = alloc()?;
            reg_merge_one(
                &mut book_rec.lifecycle,
                LifecycleState::deleted(covered),
                a,
                sup.clone(),
            )?;
            dirty_fields.push((
                SyncDomain::Books,
                book_id.clone(),
                String::new(),
                "lifecycle".to_string(),
                a,
                sup,
            ));
        }
        // Cascade to alive highlights, bookmarks, vocab_words, chats, chat_messages,
        // and present collection memberships owned by `book_id`.
        let hl_ids: Vec<String> = initial_proj
            .highlights
            .keys()
            .filter(|id| state.highlights.get(*id).is_some_and(|h| h.book_id == *book_id))
            .cloned()
            .collect();
        for hl_id in hl_ids {
            if let Some(rec) = state.highlights.get_mut(&hl_id) {
                let covered = rec.covered_fields();
                let sup = rec.lifecycle.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::Highlights,
                    hl_id,
                    String::new(),
                    "lifecycle".to_string(),
                    a,
                    sup,
                ));
            }
        }
        let bm_ids: Vec<String> = initial_proj
            .bookmarks
            .keys()
            .filter(|id| state.bookmarks.get(*id).is_some_and(|b| b.book_id == *book_id))
            .cloned()
            .collect();
        for bm_id in bm_ids {
            if let Some(rec) = state.bookmarks.get_mut(&bm_id) {
                let covered = rec.covered_fields();
                let sup = rec.lifecycle.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::Bookmarks,
                    bm_id,
                    String::new(),
                    "lifecycle".to_string(),
                    a,
                    sup,
                ));
            }
        }
        let vw_ids: Vec<String> = initial_proj
            .vocab_words
            .keys()
            .filter(|id| state.vocab_words.get(*id).is_some_and(|v| v.book_id == *book_id))
            .cloned()
            .collect();
        for vw_id in vw_ids {
            if let Some(rec) = state.vocab_words.get_mut(&vw_id) {
                let covered = rec.covered_fields();
                let sup = rec.lifecycle.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::VocabWords,
                    vw_id,
                    String::new(),
                    "lifecycle".to_string(),
                    a,
                    sup,
                ));
            }
        }
        let chat_ids: Vec<String> = initial_proj
            .chats
            .keys()
            .filter(|id| state.chats.get(*id).is_some_and(|c| c.book_id == *book_id))
            .cloned()
            .collect();
        for chat_id in chat_ids {
            if let Some(rec) = state.chats.get_mut(&chat_id) {
                let covered = rec.covered_fields();
                let sup = rec.lifecycle.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::Chats,
                    chat_id.clone(),
                    String::new(),
                    "lifecycle".to_string(),
                    a,
                    sup,
                ));
            }
            let msg_ids: Vec<String> = initial_proj
                .chat_messages
                .keys()
                .filter(|id| state.chat_messages.get(*id).is_some_and(|m| m.chat_id == chat_id))
                .cloned()
                .collect();
            for msg_id in msg_ids {
                if let Some(rec) = state.chat_messages.get_mut(&msg_id) {
                    let sup = rec.lifecycle.supersedes_all();
                    let a = alloc()?;
                    reg_merge_one(
                        &mut rec.lifecycle,
                        LifecycleState::deleted(BTreeMap::new()),
                        a,
                        sup.clone(),
                    )?;
                    dirty_fields.push((
                        SyncDomain::ChatMessages,
                        msg_id,
                        String::new(),
                        "lifecycle".to_string(),
                        a,
                        sup,
                    ));
                }
            }
        }
        let mem_cols: Vec<String> = initial_proj
            .collection_memberships
            .iter()
            .filter(|m| m.book_id == *book_id)
            .map(|m| m.collection_id.clone())
            .collect();
        for col_id in mem_cols {
            if let Some(rec) = state
                .collection_memberships
                .get_mut(&col_id)
                .and_then(|m| m.get_mut(book_id))
            {
                let sup = rec.state.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut rec.state, MembershipState::Removed, a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::CollectionMemberships,
                    col_id,
                    book_id.clone(),
                    "state".to_string(),
                    a,
                    sup,
                ));
            }
        }
    }

    // 2. Highlights (brand-new unpublished highlights + note/color edits + proven deletes)
    for (hl_id, hl) in &local.library.highlights {
        if suppressed_book_set.contains(hl.book_id.as_str()) {
            continue;
        }
        let tombstoned = baseline
            .and_then(|b| b.tombstone_ts("highlight", hl_id))
            .is_some();
        if let Some(rec) = state.highlights.get_mut(hl_id) {
            let remote_hp = initial_proj.highlights.get(hl_id);
            // If the highlight exists in `state.highlights` as an M2-deleted
            // record (`remote_hp.is_none()`), resurrect it when explicitly
            // approved via `KeepLocalAsNewEdit`!
            if remote_hp.is_none() {
                if decisions.get(&format!("highlight:{hl_id}:deleted_vs_local_edit"))
                    == Some(&ConflictDecisionChoice::KeepLocalAsNewEdit)
                {
                    let lc_sup = rec.lifecycle.supersedes_all();
                    let lc_a = alloc()?;
                    reg_merge_one(&mut rec.lifecycle, LifecycleState::alive(), lc_a, lc_sup.clone())?;
                    let col_sup = rec.color.supersedes_all();
                    let col_a = alloc()?;
                    reg_merge_one(&mut rec.color, hl.color.clone(), col_a, col_sup.clone())?;
                    let note_sup = rec.note.supersedes_all();
                    let note_a = alloc()?;
                    reg_merge_one(&mut rec.note, hl.note.clone(), note_a, note_sup.clone())?;
                    for (field, a, sup) in [
                        ("lifecycle", lc_a, lc_sup),
                        ("color", col_a, col_sup),
                        ("note", note_a, note_sup),
                    ] {
                        dirty_fields.push((
                            SyncDomain::Highlights,
                            hl_id.clone(),
                            String::new(),
                            field.to_string(),
                            a,
                            sup,
                        ));
                    }
                }
                continue;
            }
            let base_hl = baseline.and_then(|b| b.highlights.get(hl_id));
            let same_hl_owner = base_hl.is_some_and(|bh| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bh.legacy_updated_by_device_hash.as_deref(),
                )
            });
            if remote_hp.is_some_and(|hp| hp.note != hl.note) {
                let cid = format!("highlight:{hl_id}:note");
                let decision = decisions.get(&cid).copied();
                let pending_status =
                    pending.classify_highlight_note_edit(hl_id, hl, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty_idx.contains(&(
                    SyncDomain::Highlights,
                    hl_id.clone(),
                    String::new(),
                    "note".to_string(),
                ));
                let in_pending = in_pending_legacy || in_dirty;
                let is_post_m1 = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && same_hl_owner
                    && base_hl.is_some_and(|bh| {
                        hl.updated_at > bh.legacy_updated_at
                            && base_max_ts.is_some_and(|m| hl.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &hl.updated_by_device)
                    })
                    && base_hl.map(|bh| bh.note.as_ref())
                        == Some(remote_hp.and_then(|hp| hp.note.as_ref()));
                enum NoteCausalMode {
                    SupersedeAll,
                    ConcurrentSupersedeBaseline,
                    ConcurrentWithAllExisting,
                }
                let remote_matches_base = base_hl.map(|bh| bh.note.as_ref())
                    == Some(remote_hp.and_then(|hp| hp.note.as_ref()));
                let apply_mode = match decision {
                    Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => None,
                    Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => {
                        Some(NoteCausalMode::SupersedeAll)
                    }
                    Some(ConflictDecisionChoice::KeepBothAsConflict) => {
                        if remote_matches_base || base_hl.is_none() {
                            Some(NoteCausalMode::ConcurrentWithAllExisting)
                        } else {
                            Some(NoteCausalMode::ConcurrentSupersedeBaseline)
                        }
                    }
                    None if in_pending => {
                        if remote_matches_base {
                            Some(NoteCausalMode::SupersedeAll)
                        } else {
                            Some(NoteCausalMode::ConcurrentSupersedeBaseline)
                        }
                    }
                    None if is_post_m1 => Some(NoteCausalMode::SupersedeAll),
                    None => None,
                };
                if let Some(mode) = apply_mode {
                    let sup = match mode {
                        NoteCausalMode::SupersedeAll => rec.note.supersedes_all(),
                        NoteCausalMode::ConcurrentSupersedeBaseline => baseline_author_vv(
                            baseline_writer,
                            base_hl.map(|bh| bh.note_counter as u64),
                        ),
                        NoteCausalMode::ConcurrentWithAllExisting => VersionVector::new(),
                    };
                    let a = alloc()?;
                    reg_merge_one(&mut rec.note, hl.note.clone(), a, sup.clone())?;
                    dirty_fields.push((
                        SyncDomain::Highlights,
                        hl_id.clone(),
                        String::new(),
                        "note".to_string(),
                        a,
                        sup,
                    ));
                }
            }
            if remote_hp.is_some_and(|hp| hp.color.as_deref() != Some(hl.color.as_str())) {
                let cid = format!("highlight:{hl_id}:color");
                let decision = decisions.get(&cid).copied();
                let pending_status =
                    pending.classify_highlight_color_edit(hl_id, hl, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty_idx.contains(&(
                    SyncDomain::Highlights,
                    hl_id.clone(),
                    String::new(),
                    "color".to_string(),
                ));
                let in_pending = in_pending_legacy || in_dirty;
                let remote_changed = base_hl.map(|bh| bh.color.as_str())
                    != remote_hp.and_then(|hp| hp.color.as_deref());
                let is_post_m1 = !in_pending
                    && pending_status != PendingLegacyStatus::AmbiguousOrStale
                    && same_hl_owner
                    && base_hl.is_some_and(|bh| {
                        hl.updated_at > bh.legacy_updated_at
                            && base_max_ts.is_some_and(|m| hl.updated_at > m)
                            && is_local_device_or_post_m1_stamp(local, &hl.updated_by_device)
                    })
                    && !remote_changed;
                let should_apply = match decision {
                    Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                    Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                    _ => in_dirty || (in_pending_legacy && !remote_changed) || is_post_m1,
                };
                if should_apply {
                    let sup = rec.color.supersedes_all();
                    let a = alloc()?;
                    reg_merge_one(&mut rec.color, hl.color.clone(), a, sup.clone())?;
                    dirty_fields.push((
                        SyncDomain::Highlights,
                        hl_id.clone(),
                        String::new(),
                        "color".to_string(),
                        a,
                        sup,
                    ));
                }
            }
        } else if !tombstoned
            || decisions.get(&format!("highlight:{hl_id}:deleted_vs_local_edit"))
                == Some(&ConflictDecisionChoice::KeepLocalAsNewEdit)
        {
            let lc = alloc()?;
            let col_a = alloc()?;
            let note_a = alloc()?;
            state.highlights.insert(
                hl_id.clone(),
                HighlightRecord {
                    id: hl_id.clone(),
                    book_id: hl.book_id.clone(),
                    cfi_range: hl.cfi_range.clone(),
                    text_content: hl.text_content.clone(),
                    created_at: Some(hl.created_at),
                    lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                    color: reg_from_one(hl.color.clone(), col_a)?,
                    note: reg_from_one(hl.note.clone(), note_a)?,
                },
            );
            for (field, a) in [("lifecycle", lc), ("color", col_a), ("note", note_a)] {
                dirty_fields.push((
                    SyncDomain::Highlights,
                    hl_id.clone(),
                    String::new(),
                    field.to_string(),
                    a,
                    VersionVector::new(),
                ));
            }
        }
    }
    let alive_hl_deletes: Vec<String> = initial_proj
        .highlights
        .keys()
        .filter(|hl_id| {
            !local.library.highlights.contains_key(*hl_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "highlight",
                    hl_id,
                )
        })
        .cloned()
        .collect();
    for hl_id in alive_hl_deletes {
        if let Some(rec) = state.highlights.get_mut(&hl_id) {
            if rec.book_id.is_empty() || alive_books_to_delete.contains(&rec.book_id) {
                continue;
            }
            let covered = rec.covered_fields();
            let sup = rec.lifecycle.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Highlights,
                hl_id,
                String::new(),
                "lifecycle".to_string(),
                a,
                sup,
            ));
        }
    }

    // 3. Bookmarks (additions + proven deletes)
    for (bm_id, bm) in &local.library.bookmarks {
        if suppressed_book_set.contains(bm.book_id.as_str())
            || state.bookmarks.contains_key(bm_id)
            || baseline
                .and_then(|b| b.tombstone_ts("bookmark", bm_id))
                .is_some()
        {
            continue;
        }
        let lc = alloc()?;
        let lbl = alloc()?;
        state.bookmarks.insert(
            bm_id.clone(),
            BookmarkRecord {
                id: bm_id.clone(),
                book_id: bm.book_id.clone(),
                cfi: bm.cfi.clone(),
                created_at: bm.created_at,
                lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                label: reg_from_one(bm.label.clone(), lbl)?,
            },
        );
        for (field, a) in [("lifecycle", lc), ("label", lbl)] {
            dirty_fields.push((
                SyncDomain::Bookmarks,
                bm_id.clone(),
                String::new(),
                field.to_string(),
                a,
                VersionVector::new(),
            ));
        }
    }
    let alive_bm_deletes: Vec<String> = initial_proj
        .bookmarks
        .keys()
        .filter(|bm_id| {
            !local.library.bookmarks.contains_key(*bm_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "bookmark",
                    bm_id,
                )
        })
        .cloned()
        .collect();
    for bm_id in alive_bm_deletes {
        if let Some(rec) = state.bookmarks.get_mut(&bm_id) {
            if alive_books_to_delete.contains(&rec.book_id) {
                continue;
            }
            let covered = rec.covered_fields();
            let sup = rec.lifecycle.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Bookmarks,
                bm_id,
                String::new(),
                "lifecycle".to_string(),
                a,
                sup,
            ));
        }
    }

    // 4. Vocab words (idempotent schedule updates, O(1) bounded reviews, proven deletes)
    for (v_id, v) in &local.library.vocab_words {
        if suppressed_book_set.contains(v.book_id.as_str()) {
            continue;
        }
        let local_rc = u64::try_from(v.review_count).map_err(|_| {
            RecoveryError::CorruptState(format!(
                "vocab {v_id} has negative review_count {}",
                v.review_count
            ))
        })?;
        let mastery = match v.mastery.as_str() {
            "learning" => VocabMastery::Learning,
            "mastered" => VocabMastery::Mastered,
            _ => VocabMastery::New,
        };
        if let Some(rec) = state.vocab_words.get_mut(v_id) {
            let base_v = baseline.and_then(|b| b.vocab_words.get(v_id));
            let remote_vp = initial_proj.vocab_words.get(v_id);
            let schedule_changed = remote_vp.is_some_and(|vp| {
                vp.mastery != mastery || vp.next_review_at != v.next_review_at
            });
            // Compute independent local review delta relative to baseline (NEVER
            // subtracting merged remote reviews, and NEVER re-adding once v2 is active!).
            let base_rc = base_v
                .map(|bv| u64::try_from(bv.review_count).unwrap_or(0))
                .unwrap_or(0);
            let delta = if local_already_v2 {
                0
            } else {
                local_rc.saturating_sub(base_rc)
            };
            if !schedule_changed && delta == 0 {
                continue;
            }
            let cid = format!("vocab:{v_id}:schedule");
            let decision = decisions.get(&cid).copied();
            let pending_status =
                pending.classify_vocab_schedule_edit(v_id, v, local, baseline);
            let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
            let in_dirty = dirty_idx
                .iter()
                .any(|(d, eid, _, _)| *d == SyncDomain::VocabWords && eid == v_id);
            let in_pending = in_pending_legacy || in_dirty;
            let same_owner = base_v.is_some_and(|bv| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bv.legacy_updated_by_device_hash.as_deref(),
                )
            });
            let remote_sched_changed = base_v.is_some_and(|bv| {
                remote_vp.is_some_and(|vp| {
                    bv.mastery != vp.mastery.as_str() || bv.next_review_at != vp.next_review_at
                })
            });
            let is_post_m1 = !in_pending
                && pending_status != PendingLegacyStatus::AmbiguousOrStale
                && same_owner
                && base_v.is_some_and(|bv| {
                    v.updated_at > bv.legacy_updated_at
                        && base_max_ts.is_some_and(|m| v.updated_at > m)
                        && is_local_device_or_post_m1_stamp(local, &v.updated_by_device)
                });
            let should_apply_sched = match decision {
                Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                _ => in_dirty || ((in_pending_legacy || is_post_m1) && !remote_sched_changed),
            };
            let should_apply_reviews = match decision {
                Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                _ => in_pending_legacy || is_post_m1,
            };
            if should_apply_sched && schedule_changed {
                let sup = rec.schedule.supersedes_all();
                let a = alloc()?;
                reg_merge_one(
                    &mut rec.schedule,
                    VocabSchedule {
                        mastery,
                        next_review_at: v.next_review_at,
                    },
                    a,
                    sup.clone(),
                )?;
                dirty_fields.push((
                    SyncDomain::VocabWords,
                    v_id.clone(),
                    String::new(),
                    "schedule".to_string(),
                    a,
                    sup,
                ));
            }
            if should_apply_reviews && delta > 0 {
                if delta > MAX_RECOVERY_REVIEW_DELTA {
                    return Err(RecoveryError::CorruptState(format!(
                        "vocab {v_id} review_count delta {delta} exceeds bounded maximum {MAX_RECOVERY_REVIEW_DELTA}"
                    )));
                }
                let next_writer_inc = rec
                    .reviews
                    .writer_increments
                    .get(&writer_id)
                    .copied()
                    .unwrap_or(0)
                    .checked_add(delta)
                    .ok_or_else(|| {
                        RecoveryError::Merge(MergeError::ReviewCountOverflow {
                            id: v_id.clone(),
                        })
                    })?;
                rec.reviews.writer_increments.insert(writer_id, next_writer_inc);
                rec.reviews.total_checked(v_id)?;
                review_deltas.push((v_id.clone(), delta));
            }
        } else if baseline
            .and_then(|b| b.tombstone_ts("vocab", v_id))
            .is_none()
        {
            let lc = alloc()?;
            let sched = alloc()?;
            state.vocab_words.insert(
                v_id.clone(),
                VocabWordRecord {
                    id: v_id.clone(),
                    book_id: v.book_id.clone(),
                    word: v.word.clone(),
                    definition: v.definition.clone(),
                    context_sentence: v.context_sentence.clone(),
                    context_explanation: v.context_explanation.clone(),
                    cfi: v.cfi.clone(),
                    created_at: v.created_at,
                    lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                    schedule: reg_from_one(
                        VocabSchedule {
                            mastery,
                            next_review_at: v.next_review_at,
                        },
                        sched,
                    )?,
                    reviews: ReviewCounter::new(local_rc),
                },
            );
            for (field, a) in [("lifecycle", lc), ("schedule", sched)] {
                dirty_fields.push((
                    SyncDomain::VocabWords,
                    v_id.clone(),
                    String::new(),
                    field.to_string(),
                    a,
                    VersionVector::new(),
                ));
            }
        }
    }
    let alive_vocab_deletes: Vec<String> = initial_proj
        .vocab_words
        .keys()
        .filter(|v_id| {
            !local.library.vocab_words.contains_key(*v_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "vocab",
                    v_id,
                )
        })
        .cloned()
        .collect();
    for v_id in alive_vocab_deletes {
        if let Some(rec) = state.vocab_words.get_mut(&v_id) {
            if alive_books_to_delete.contains(&rec.book_id) {
                continue;
            }
            let covered = rec.covered_fields();
            let sup = rec.lifecycle.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::VocabWords,
                v_id,
                String::new(),
                "lifecycle".to_string(),
                a,
                sup,
            ));
        }
    }

    // 5. Collections & memberships (renames/reorders + decisions + proven deletes/removes)
    for (col_id, col) in &local.library.collections {
        if let Some(rec) = state.collections.get_mut(col_id) {
            let base_c = baseline.and_then(|b| b.collections.get(col_id));
            let same_owner = base_c.is_some_and(|bc| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bc.legacy_updated_by_device_hash.as_deref(),
                )
            });
            let is_post_m1 = same_owner
                && base_c.is_some_and(|bc| {
                    col.updated_at > bc.legacy_updated_at
                        && base_max_ts.is_some_and(|m| col.updated_at > m)
                        && is_local_device_or_post_m1_stamp(local, &col.updated_by_device)
                });
            if rec.name.project_scalar().map(String::as_str) != Some(col.name.as_str()) {
                let pending_status =
                    pending.classify_collection_rename(col_id, col, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty_idx.contains(&(
                    SyncDomain::Collections,
                    col_id.clone(),
                    String::new(),
                    "name".to_string(),
                ));
                let remote_changed = base_c.map(|bc| bc.name.as_str())
                    != rec.name.project_scalar().map(String::as_str);
                let decision = decisions.get(&format!("collection:{col_id}:name")).copied();
                let should_apply = match decision {
                    Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                    Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                    _ => {
                        in_dirty
                            || ((in_pending_legacy
                                || (is_post_m1
                                    && pending_status != PendingLegacyStatus::AmbiguousOrStale))
                                && !remote_changed)
                    }
                };
                if should_apply {
                    let sup = rec.name.supersedes_all();
                    let a = alloc()?;
                    reg_merge_one(&mut rec.name, col.name.clone(), a, sup.clone())?;
                    dirty_fields.push((
                        SyncDomain::Collections,
                        col_id.clone(),
                        String::new(),
                        "name".to_string(),
                        a,
                        sup,
                    ));
                }
            }
            if rec.sort_order.project_scalar().copied() != Some(col.sort_order) {
                let pending_status =
                    pending.classify_collection_reorder(col_id, col, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty_idx.contains(&(
                    SyncDomain::Collections,
                    col_id.clone(),
                    String::new(),
                    "sort_order".to_string(),
                ));
                let remote_changed = base_c.map(|bc| bc.sort_order)
                    != rec.sort_order.project_scalar().copied().map(i64::from);
                let decision = decisions
                    .get(&format!("collection:{col_id}:sort_order"))
                    .copied();
                let should_apply = match decision {
                    Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                    Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                    _ => {
                        in_dirty
                            || ((in_pending_legacy
                                || (is_post_m1
                                    && pending_status != PendingLegacyStatus::AmbiguousOrStale))
                                && !remote_changed)
                    }
                };
                if should_apply {
                    let sup = rec.sort_order.supersedes_all();
                    let a = alloc()?;
                    reg_merge_one(&mut rec.sort_order, col.sort_order, a, sup.clone())?;
                    dirty_fields.push((
                        SyncDomain::Collections,
                        col_id.clone(),
                        String::new(),
                        "sort_order".to_string(),
                        a,
                        sup,
                    ));
                }
            }
        } else if baseline
            .and_then(|b| b.tombstone_ts("collection", col_id))
            .is_none()
        {
            let lc = alloc()?;
            let name_a = alloc()?;
            let order_a = alloc()?;
            state.collections.insert(
                col_id.clone(),
                CollectionRecord {
                    id: col_id.clone(),
                    created_at: col.created_at,
                    lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                    name: reg_from_one(col.name.clone(), name_a)?,
                    sort_order: reg_from_one(col.sort_order, order_a)?,
                },
            );
            for (field, a) in [
                ("lifecycle", lc),
                ("name", name_a),
                ("sort_order", order_a),
            ] {
                dirty_fields.push((
                    SyncDomain::Collections,
                    col_id.clone(),
                    String::new(),
                    field.to_string(),
                    a,
                    VersionVector::new(),
                ));
            }
        }
    }
    let alive_col_deletes: Vec<String> = initial_proj
        .collections
        .keys()
        .filter(|col_id| {
            !local.library.collections.contains_key(*col_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "collection",
                    col_id,
                )
        })
        .cloned()
        .collect();
    for col_id in &alive_col_deletes {
        if let Some(rec) = state.collections.get_mut(col_id) {
            let covered = rec.covered_fields();
            let sup = rec.lifecycle.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Collections,
                col_id.clone(),
                String::new(),
                "lifecycle".to_string(),
                a,
                sup,
            ));
        }
        let col_mems: Vec<String> = initial_proj
            .collection_memberships
            .iter()
            .filter(|m| m.collection_id == *col_id)
            .map(|m| m.book_id.clone())
            .collect();
        for book_id in col_mems {
            if let Some(mrec) = state
                .collection_memberships
                .get_mut(col_id)
                .and_then(|m| m.get_mut(&book_id))
            {
                let sup = mrec.state.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut mrec.state, MembershipState::Removed, a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::CollectionMemberships,
                    col_id.clone(),
                    book_id,
                    "state".to_string(),
                    a,
                    sup,
                ));
            }
        }
    }

    for (col_id, book_id) in local.library.memberships.keys() {
        if suppressed_book_set.contains(book_id.as_str()) {
            continue;
        }
        let already_present = initial_proj
            .collection_memberships
            .iter()
            .any(|m| m.collection_id == *col_id && m.book_id == *book_id);
        if already_present {
            continue;
        }
        let key = format!("{col_id}:{book_id}");
        let base_tomb_ts = baseline.and_then(|b| b.tombstone_ts("collection_book", &key));
        let parent_col_v2_deleted = initial_state_for_delete_checks
            .collections
            .get(col_id)
            .is_some_and(|c| {
                !initial_proj.collections.contains_key(col_id)
                    && reg_has_non_baseline_author(&c.lifecycle, baseline_writer)
            });
        if let Some(mrec) = state
            .collection_memberships
            .get_mut(col_id)
            .and_then(|m| m.get_mut(book_id))
        {
            let remote_v2_removed = reg_has_non_baseline_author(&mrec.state, baseline_writer);
            let pending_add_ts = pending.pending_membership_add_max_ts(col_id, book_id);
            let allow_readd = !remote_v2_removed
                && !parent_col_v2_deleted
                && pending_add_ts.is_some_and(|add_ts| {
                    base_tomb_ts.is_none_or(|dts| {
                        add_ts > dts && base_max_ts.is_some_and(|m| add_ts > m)
                    })
                });
            if allow_readd {
                let sup = mrec.state.supersedes_all();
                let a = alloc()?;
                reg_merge_one(&mut mrec.state, MembershipState::Present, a, sup.clone())?;
                dirty_fields.push((
                    SyncDomain::CollectionMemberships,
                    col_id.clone(),
                    book_id.clone(),
                    "state".to_string(),
                    a,
                    sup,
                ));
            }
            continue;
        }
        if parent_col_v2_deleted {
            continue;
        }
        if let Some(dts) = base_tomb_ts {
            let allow_new = pending
                .pending_membership_add_max_ts(col_id, book_id)
                .is_some_and(|add_ts| add_ts > dts && base_max_ts.is_some_and(|m| add_ts > m));
            if !allow_new {
                continue;
            }
        }
        let a = alloc()?;
        state
            .collection_memberships
            .entry(col_id.clone())
            .or_default()
            .insert(
                book_id.clone(),
                CollectionMembershipRecord {
                    collection_id: col_id.clone(),
                    book_id: book_id.clone(),
                    state: reg_from_one(MembershipState::Present, a)?,
                },
            );
        dirty_fields.push((
            SyncDomain::CollectionMemberships,
            col_id.clone(),
            book_id.clone(),
            "state".to_string(),
            a,
            VersionVector::new(),
        ));
    }
    let alive_mem_removes: Vec<(String, String)> = initial_proj
        .collection_memberships
        .iter()
        .filter(|m| {
            let pair = (m.collection_id.clone(), m.book_id.clone());
            let key = format!("{}:{}", m.collection_id, m.book_id);
            !local.library.memberships.contains_key(&pair)
                && !alive_books_to_delete.contains(&m.book_id)
                && !alive_col_deletes.contains(&m.collection_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "collection_book",
                    &key,
                )
        })
        .map(|m| (m.collection_id.clone(), m.book_id.clone()))
        .collect();
    for (col_id, book_id) in alive_mem_removes {
        if let Some(mrec) = state
            .collection_memberships
            .get_mut(&col_id)
            .and_then(|m| m.get_mut(&book_id))
        {
            let sup = mrec.state.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut mrec.state, MembershipState::Removed, a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::CollectionMemberships,
                col_id,
                book_id,
                "state".to_string(),
                a,
                sup,
            ));
        }
    }

    // 6. Chats & messages (additions + title/pinned edits + proven deletes)
    for (chat_id, ch) in &local.library.chats {
        if suppressed_book_set.contains(ch.book_id.as_str()) {
            continue;
        }
        if let Some(rec) = state.chats.get_mut(chat_id) {
            let base_ch = baseline.and_then(|b| b.chats.get(chat_id));
            let same_owner = base_ch.is_some_and(|bc| {
                is_same_device_post_m1_owner(
                    local,
                    baseline,
                    bc.legacy_updated_by_device_hash.as_deref(),
                )
            });
            let is_post_m1 = same_owner
                && base_ch.is_some_and(|bc| {
                    ch.updated_at > bc.legacy_updated_at
                        && base_max_ts.is_some_and(|m| ch.updated_at > m)
                        && is_local_device_or_post_m1_stamp(local, &ch.updated_by_device)
                });
            if rec.title.project_scalar().map(String::as_str) != Some(ch.title.as_str()) {
                let pending_status = pending.classify_chat_rename(chat_id, ch, local, baseline);
                let in_pending_legacy = pending_status == PendingLegacyStatus::ProvenUnsent;
                let in_dirty = dirty_idx.contains(&(
                    SyncDomain::Chats,
                    chat_id.clone(),
                    String::new(),
                    "title".to_string(),
                ));
                let remote_changed = base_ch.map(|bc| bc.title.as_str())
                    != rec.title.project_scalar().map(String::as_str);
                let decision = decisions.get(&format!("chat:{chat_id}:title")).copied();
                let should_apply = match decision {
                    Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                    Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                    _ => {
                        in_dirty
                            || ((in_pending_legacy
                                || (is_post_m1
                                    && pending_status != PendingLegacyStatus::AmbiguousOrStale))
                                && !remote_changed)
                    }
                };
                if should_apply {
                    let sup = rec.title.supersedes_all();
                    let a = alloc()?;
                    reg_merge_one(&mut rec.title, ch.title.clone(), a, sup.clone())?;
                    dirty_fields.push((
                        SyncDomain::Chats,
                        chat_id.clone(),
                        String::new(),
                        "title".to_string(),
                        a,
                        sup,
                    ));
                }
            }
            if rec.pinned.project_scalar().copied() != Some(ch.pinned) {
                let in_dirty = dirty_idx.contains(&(
                    SyncDomain::Chats,
                    chat_id.clone(),
                    String::new(),
                    "pinned".to_string(),
                ));
                let decision = decisions.get(&format!("chat:{chat_id}:pinned")).copied();
                let should_apply = match decision {
                    Some(ConflictDecisionChoice::KeepLocalAsNewEdit) => true,
                    Some(ConflictDecisionChoice::KeepRemoteOrBaseline) => false,
                    _ => in_dirty || is_post_m1,
                };
                if should_apply {
                    let sup = rec.pinned.supersedes_all();
                    let a = alloc()?;
                    reg_merge_one(&mut rec.pinned, ch.pinned, a, sup.clone())?;
                    dirty_fields.push((
                        SyncDomain::Chats,
                        chat_id.clone(),
                        String::new(),
                        "pinned".to_string(),
                        a,
                        sup,
                    ));
                }
            }
            continue;
        }
        if baseline
            .and_then(|b| b.tombstone_ts("chat", chat_id))
            .is_some()
        {
            continue;
        }
        let lc = alloc()?;
        let t_a = alloc()?;
        let p_a = alloc()?;
        state.chats.insert(
            chat_id.clone(),
            ChatRecord {
                id: chat_id.clone(),
                book_id: ch.book_id.clone(),
                model: ch.model.clone(),
                metadata: ch.metadata.clone(),
                created_at: ch.created_at,
                lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                title: reg_from_one(ch.title.clone(), t_a)?,
                pinned: reg_from_one(ch.pinned, p_a)?,
            },
        );
        for (field, a) in [("lifecycle", lc), ("title", t_a), ("pinned", p_a)] {
            dirty_fields.push((
                SyncDomain::Chats,
                chat_id.clone(),
                String::new(),
                field.to_string(),
                a,
                VersionVector::new(),
            ));
        }
    }
    let alive_chat_deletes: Vec<String> = initial_proj
        .chats
        .keys()
        .filter(|chat_id| {
            !local.library.chats.contains_key(*chat_id)
                && is_proven_local_delete(
                    local,
                    &pending,
                    baseline,
                    &initial_state_for_delete_checks,
                    baseline_writer,
                    "chat",
                    chat_id,
                )
        })
        .cloned()
        .collect();
    for chat_id in alive_chat_deletes {
        if let Some(rec) = state.chats.get_mut(&chat_id) {
            if alive_books_to_delete.contains(&rec.book_id) {
                continue;
            }
            let covered = rec.covered_fields();
            let sup = rec.lifecycle.supersedes_all();
            let a = alloc()?;
            reg_merge_one(&mut rec.lifecycle, LifecycleState::deleted(covered), a, sup.clone())?;
            dirty_fields.push((
                SyncDomain::Chats,
                chat_id.clone(),
                String::new(),
                "lifecycle".to_string(),
                a,
                sup,
            ));
        }
        let msg_ids: Vec<String> = initial_proj
            .chat_messages
            .keys()
            .filter(|id| state.chat_messages.get(*id).is_some_and(|m| m.chat_id == chat_id))
            .cloned()
            .collect();
        for msg_id in msg_ids {
            if let Some(rec) = state.chat_messages.get_mut(&msg_id) {
                let sup = rec.lifecycle.supersedes_all();
                let a = alloc()?;
                reg_merge_one(
                    &mut rec.lifecycle,
                    LifecycleState::deleted(BTreeMap::new()),
                    a,
                    sup.clone(),
                )?;
                dirty_fields.push((
                    SyncDomain::ChatMessages,
                    msg_id,
                    String::new(),
                    "lifecycle".to_string(),
                    a,
                    sup,
                ));
            }
        }
    }

    // Order new chat messages deterministically per chat above existing max order.
    let mut new_msgs_by_chat: BTreeMap<String, Vec<&super::inventory::MaterializedChatMessage>> =
        BTreeMap::new();
    for (msg_id, msg) in &local.library.chat_messages {
        let parent_book_suppressed = local
            .library
            .chats
            .get(&msg.chat_id)
            .is_some_and(|c| suppressed_book_set.contains(c.book_id.as_str()));
        if parent_book_suppressed
            || state.chat_messages.contains_key(msg_id)
            || baseline
                .and_then(|b| b.tombstone_ts("chat_message", msg_id))
                .is_some()
            || baseline
                .and_then(|b| b.tombstone_ts("chat", &msg.chat_id))
                .is_some()
        {
            continue;
        }
        new_msgs_by_chat
            .entry(msg.chat_id.clone())
            .or_default()
            .push(msg);
    }
    for (chat_id, mut list) in new_msgs_by_chat {
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        let mut next_order = state
            .chat_messages
            .values()
            .filter(|m| m.chat_id == chat_id)
            .map(|m| m.order)
            .max()
            .unwrap_or(0);
        for msg in list {
            next_order = next_order
                .checked_add(1)
                .ok_or_else(|| RecoveryError::CorruptState("chat message order overflow".into()))?;
            let lc = alloc()?;
            state.chat_messages.insert(
                msg.id.clone(),
                ChatMessageRecord {
                    id: msg.id.clone(),
                    chat_id: msg.chat_id.clone(),
                    role: msg.role.clone(),
                    content: msg.content.clone(),
                    context: msg.context.clone(),
                    metadata: msg.metadata.clone(),
                    order: next_order,
                    created_at: msg.created_at,
                    lifecycle: reg_from_one(LifecycleState::alive(), lc)?,
                },
            );
            dirty_fields.push((
                SyncDomain::ChatMessages,
                msg.id.clone(),
                String::new(),
                "lifecycle".to_string(),
                lc,
                VersionVector::new(),
            ));
        }
    }

    state.normalize()?;
    validate_merged_state_wire_invariants(state)?;

    Ok(LayeredLocalEditsOutcome {
        final_counter: counter,
        dirty_fields,
        review_deltas,
    })
}

fn reg_from_one<T: Clone + Eq>(
    value: T,
    author: AuthoringPair,
) -> RecoveryResult<FieldRegister<T>> {
    let cand = FieldCandidate::new(value, author, VersionVector::new())?;
    FieldRegister::from_candidate(cand).map_err(RecoveryError::Merge)
}

fn reg_merge_one<T: Clone + Eq>(
    reg: &mut FieldRegister<T>,
    value: T,
    author: AuthoringPair,
    supersedes: VersionVector,
) -> RecoveryResult<()> {
    let cand = FieldCandidate::new(value, author, supersedes)?;
    let single = FieldRegister::from_candidate(cand)?;
    let _ = reg.merge_into(&single)?;
    Ok(())
}

fn baseline_author_vv(writer: Option<WriterId>, counter: Option<u64>) -> VersionVector {
    let mut vv = VersionVector::new();
    if let (Some(w), Some(c)) = (writer, counter) {
        vv.observe(w, c);
    }
    vv
}
