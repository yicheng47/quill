//! IPC command entry points for Library Sync & legacy recovery (#370 M5b).
//!
//! Thin wrappers delegating all authority, activation guards, consent
//! verification, staging, and redaction to `Core::sync_controller`.

use std::collections::HashMap;

use crate::error::AppResult;
use crate::host::Core;
use crate::sync::controller::{
    CheckIcloudResult, ConfirmSyncResult, LegacyResetConfirmResult, LegacyResetPreviewView,
    LibrarySyncStatusSnapshot, RecoveryActionResult, SyncPreviewView,
};
use crate::sync::reader_state::{
    BookDeleteStateView, BookSyncStateView, EntitySurvivalActionResult, EntitySurvivalView,
    HighlightSyncStateView, OpenReadingSessionResult, ReadingPositionsStateView,
    ResolveHighlightNoteResult, ResolveReadingPositionResult,
};

pub fn library_sync_get_status(core: &Core) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.get_status()
}

pub fn library_sync_check_icloud(
    core: &Core,
    mode: Option<String>,
    target_library_id: Option<String>,
    materialize_evicted: bool,
) -> AppResult<CheckIcloudResult> {
    core.sync_controller
        .check_icloud(mode, target_library_id, materialize_evicted)
}

pub fn library_sync_preview(
    core: &Core,
    scenario: String,
    inspection_handle: Option<String>,
    target_library_id: Option<String>,
    explicit_baseline_id: Option<String>,
    account_switch_approved: bool,
    materialize_evicted: bool,
) -> AppResult<SyncPreviewView> {
    core.sync_controller.preview_sync(
        &scenario,
        inspection_handle,
        target_library_id,
        explicit_baseline_id,
        account_switch_approved,
        materialize_evicted,
    )
}

pub fn library_sync_cancel_preview(core: &Core, preview_handle: Option<String>) -> AppResult<()> {
    core.sync_controller.cancel_preview(preview_handle)
}

pub fn library_sync_confirm(
    core: &Core,
    preview_handle: String,
    decisions: HashMap<String, String>,
    acknowledged_disclosure_id: Option<String>,
    account_switch_confirmed: bool,
) -> AppResult<ConfirmSyncResult> {
    core.sync_controller.confirm_sync(
        &preview_handle,
        decisions,
        acknowledged_disclosure_id,
        account_switch_confirmed,
    )
}

pub fn library_sync_sync_now(core: &Core) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.sync_now()
}

pub fn library_sync_retry(core: &Core) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.retry_sync()
}

pub fn library_sync_retry_book(
    core: &Core,
    book_id: String,
) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.retry_book_download(&book_id)
}

pub fn library_sync_resume_same_account(core: &Core) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.resume_same_account()
}

pub fn library_sync_disconnect(core: &Core) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.disconnect()
}

pub fn library_sync_resume_recovery(
    core: &Core,
    run_id: String,
) -> AppResult<RecoveryActionResult> {
    core.sync_controller.resume_recovery_run(&run_id)
}

pub fn library_sync_rollback_recovery(
    core: &Core,
    run_id: String,
) -> AppResult<RecoveryActionResult> {
    core.sync_controller.rollback_recovery(&run_id)
}

pub fn library_sync_cancel_recovery(
    core: &Core,
    run_id: String,
) -> AppResult<RecoveryActionResult> {
    core.sync_controller.cancel_recovery(&run_id)
}

pub fn library_sync_preview_legacy_reset(core: &Core) -> AppResult<LegacyResetPreviewView> {
    core.sync_controller.preview_legacy_reset()
}

pub fn library_sync_cancel_legacy_reset(
    core: &Core,
    reset_handle: Option<String>,
) -> AppResult<()> {
    core.sync_controller.cancel_legacy_reset_preview(reset_handle)
}

pub fn library_sync_confirm_legacy_reset(
    core: &Core,
    reset_handle: String,
) -> AppResult<LegacyResetConfirmResult> {
    core.sync_controller.confirm_legacy_reset(&reset_handle)
}

pub fn library_sync_dismiss_legacy_reset(core: &Core) -> AppResult<LibrarySyncStatusSnapshot> {
    core.sync_controller.dismiss_legacy_reset()
}

// -----------------------------------------------------------------------------
// Reader positions, conflicting edits, survival & availability (#370 M5c)
// -----------------------------------------------------------------------------

pub fn sync_get_book_states(
    core: &Core,
    book_ids: Vec<String>,
) -> AppResult<Vec<BookSyncStateView>> {
    crate::sync::reader_state::get_book_sync_states(core, &book_ids)
}

pub fn sync_get_book_delete_state(
    core: &Core,
    book_id: String,
) -> AppResult<Option<BookDeleteStateView>> {
    crate::sync::reader_state::get_book_delete_state(core, &book_id)
}

pub fn sync_open_reading_session(
    core: &Core,
    book_id: String,
) -> AppResult<OpenReadingSessionResult> {
    crate::sync::reader_state::open_reading_session(core, &book_id)
}

pub fn sync_close_reading_session(core: &Core, session_id: String) -> AppResult<()> {
    crate::sync::reader_state::close_reading_session(core, &session_id)
}

pub fn sync_get_reading_positions(
    core: &Core,
    book_id: String,
    session_id: Option<String>,
) -> AppResult<ReadingPositionsStateView> {
    crate::sync::reader_state::get_reading_positions(core, &book_id, session_id.as_deref())
}

#[allow(clippy::too_many_arguments)]
pub fn sync_resolve_reading_position(
    core: &Core,
    book_id: String,
    session_id: Option<String>,
    status: String,
    progress: u8,
    locator: Option<String>,
    shown_version_tokens: Vec<String>,
    expected_state_token: String,
) -> AppResult<ResolveReadingPositionResult> {
    crate::sync::reader_state::resolve_reading_position_choice(
        core,
        &book_id,
        session_id.as_deref(),
        &status,
        progress,
        locator,
        &shown_version_tokens,
        &expected_state_token,
    )
}

pub fn sync_get_highlight_states(
    core: &Core,
    highlight_ids: Vec<String>,
) -> AppResult<Vec<HighlightSyncStateView>> {
    crate::sync::reader_state::get_highlight_sync_states(core, &highlight_ids)
}

pub fn sync_resolve_highlight_note(
    core: &Core,
    highlight_id: String,
    note: Option<String>,
    shown_version_tokens: Vec<String>,
    expected_state_token: String,
) -> AppResult<ResolveHighlightNoteResult> {
    crate::sync::reader_state::resolve_highlight_note_choice(
        core,
        &highlight_id,
        note,
        &shown_version_tokens,
        &expected_state_token,
    )
}

pub fn sync_get_entity_survivals(
    core: &Core,
    entity_kind: String,
    entity_ids: Vec<String>,
) -> AppResult<Vec<EntitySurvivalView>> {
    crate::sync::reader_state::get_entity_survivals(core, &entity_kind, &entity_ids)
}

pub fn sync_keep_entity(
    core: &Core,
    entity_kind: String,
    entity_id: String,
    shown_deletion_tokens: Vec<String>,
    expected_state_token: String,
) -> AppResult<EntitySurvivalActionResult> {
    crate::sync::reader_state::keep_survived_entity(
        core,
        &entity_kind,
        &entity_id,
        &shown_deletion_tokens,
        &expected_state_token,
    )
}

pub fn sync_delete_survived_entity(
    core: &Core,
    entity_kind: String,
    entity_id: String,
    expected_state_token: String,
) -> AppResult<EntitySurvivalActionResult> {
    crate::sync::reader_state::delete_survived_entity(
        core,
        &entity_kind,
        &entity_id,
        &expected_state_token,
    )
}
