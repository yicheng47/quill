//! IPC command entry points for Library Sync & legacy recovery (#370 M5b).
//!
//! Thin wrappers delegating all authority, activation guards, consent
//! verification, staging, and redaction to `Core::sync_controller`.

use std::collections::HashMap;

use crate::error::AppResult;
use crate::host::Core;
use crate::sync::controller::{
    CheckIcloudResult, ConfirmSyncResult, LibrarySyncStatusSnapshot, RecoveryActionResult,
    SyncPreviewView,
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
