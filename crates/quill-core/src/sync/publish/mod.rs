//! Minimal provider object operations, deterministic simulated provider,
//! offline resumable publication planner, and durable SQLite publication engine
//! (#370 M3b).
//!
//! This module stays strictly offline and isolated from app commands, UI, MCP,
//! and real cloud providers. Production transfer remains disabled and
//! `ProtectionMode::UnencryptedTestDraft` is rejected outside the simulator.

mod durable;
mod planner;
mod provider;

#[cfg(test)]
mod durable_tests;
#[cfg(test)]
mod tests;

pub(crate) use durable::{
    check_not_aborted, compute_state_fingerprint, delete_staged_rows_in_tx,
    detect_relayed_writer_fork, disconnect_paused_destination,
    ensure_no_live_unsuperseded_abandoned_manifest,
    ensure_publication_schema_ready_on, is_exact_staged_manifest_in_flight,
    load_active_destination_on, load_staged_generation_summary_on,
    load_writer_confirmed_ceiling_and_abandoned_on,
    merge_remote_branch_in_tx, observe_and_confirm_staged_with_abort, pause_destination_unsupported,
    plan_remote_compatibility_and_forks, publish_cycle_with_remote_check_and_abort,
    record_abandoned_receipt_in_tx, record_remote_blobs_in_tx, remove_owned_pinned_files,
    replica_state_is_empty, verify_active_binding_on, VerifiedRemoteBranch,
};
pub use durable::{
    abandon_paused_staged_generation, bind_destination, check_remote_compatibility_and_forks,
    deliver_confirmation_callback, disconnect_destination, handle_account_change,
    load_active_destination, load_destination, load_destination_writer,
    load_staged_generation_summary, merge_verified_remote_peer, observe_and_confirm_staged,
    pause_binding_for_account_change, publish_cycle, resume_destination_if_account_matches,
    stage_or_resume_local, upload_staged_to_provider, AccountChangeOutcome, BindingToken,
    ConfirmOutcome, ConfirmationCallback, DestinationKey, DestinationRecord, DestinationStatus,
    DestinationWriterRecord, DurablePublishError, DurablePublishResult, PublishCycleOutcome,
    RemoteCheckOutcome, StageLocalOutcome, StagedGenerationSummary, UploadOutcome,
    PUBLICATION_SCHEMA_VERSION,
};
pub use planner::{
    plan_publication, plan_publication_with_resolver, plan_publication_with_resolver_and_mode,
    reconstruct_generation_from_provider, reconstruct_latest_complete_generation,
    reconstruct_library_view, reconstruct_library_view_with_mode,
    validate_protection_mode_for_runtime, verify_blob_file_streaming,
    BlobPayloadSource, LatestGenerationScan, ObjectUploadState, PlannedBlob, PlannedObject,
    PublicationPlan, PublicationRuntimeMode, PublicationSession, PublishError, PublishProgress,
    PublishResult, PublishStatus, ReconstructError, ReconstructResult, StreamingPublicationPlan,
};
pub use provider::{
    ConfirmAction, ConfirmationStatus, ObjectMeta, ObjectSummary, ProviderError, ProviderMetrics,
    ProviderOp, ProviderResult, PutOutcome, SimulatedProvider, SyncObjectProvider,
};
