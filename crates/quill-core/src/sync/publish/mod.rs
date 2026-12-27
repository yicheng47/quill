//! Minimal provider object operations, deterministic simulated provider, and
//! offline resumable publication planning (#370 M3b first handoff).
//!
//! This module stays strictly offline and isolated: no network, no provider
//! SDK, no SQLite queue, no remote download worker, and no wiring into app
//! commands or MCP.

mod planner;
mod provider;

#[cfg(test)]
mod tests;

pub use planner::{
    plan_publication, reconstruct_generation_from_provider, reconstruct_latest_complete_generation,
    reconstruct_library_view, LatestGenerationScan, ObjectUploadState, PlannedObject,
    PublicationPlan, PublicationSession, PublishError, PublishProgress, PublishResult,
    PublishStatus, ReconstructError, ReconstructResult,
};
pub use provider::{
    ConfirmAction, ConfirmationStatus, ObjectMeta, ObjectSummary, ProviderError, ProviderOp,
    ProviderResult, PutOutcome, SimulatedProvider, SyncObjectProvider,
};
