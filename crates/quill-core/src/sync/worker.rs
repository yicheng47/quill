//! Single controlled background sync worker integrated with `Core` and host
//! lifecycle (#370 M4b).
//!
//! Safety & lifecycle guarantees:
//! - Disabled / dormant by default at startup: zero threads spawned, zero
//!   Apple ubiquity APIs invoked, zero provider I/O while sync is off.
//! - Runs at most ONE reconciliation pass at a time on a dedicated worker
//!   thread off the UI/main thread and outside SQLite write locks.
//! - Coalesces bursts of rapid local edits (e.g. rapid page turns) with a
//!   bounded delay (`local_edit_debounce` + `local_edit_max_delay`) while
//!   preserving an explicit immediate manual flush / retry path.
//! - Prevents echo loops: local-edit wakeups fire ONLY when
//!   `sync::capture::with_synced_tx` commits dirty revisions (never from remote
//!   projection or unchanged no-op writes).
//! - Covers Launch, Resume, Periodic, RemoteNotification, local edits,
//!   `.mcp-notify` (plus missed `.mcp-notify` recovery), Manual / ManualRetry,
//!   Repair, AccountChange pause, Disconnect, cancellation, and strictly
//!   bounded Shutdown.
//! - Invalidates stale callbacks via `(session_generation, binding_epoch)` and
//!   live native account token checks BEFORE committing or dispatching any host
//!   events.
//! - Emits only redacted status snapshots and entity IDs — never private
//!   tokens, filesystem paths, or personal data.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::host::ShellHost;
use crate::secrets::Secrets;
use crate::sync::format::LibraryId;
use crate::sync::icloud::{
    verify_or_pause_bound_account, AccountVerification, IcloudConsent, IcloudError,
    IcloudObserverHandle, IcloudProvider, IcloudSystemBackend, ICLOUD_PROVIDER_NAME,
};
use crate::sync::publish::{
    disconnect_destination, handle_account_change, load_destination, BindingToken,
    DestinationStatus, DurablePublishError, PublishCycleOutcome, PublicationRuntimeMode,
    SyncObjectProvider,
};
use crate::sync::reconcile::{
    reconcile, AffectedIds, ReconcileError, ReconcileOptions, ReconcileReport, ReconcileTrigger,
};

pub const DEFAULT_LOCAL_EDIT_DEBOUNCE: Duration = Duration::from_millis(1_500);
pub const DEFAULT_LOCAL_EDIT_MAX_DELAY: Duration = Duration::from_millis(5_000);
pub const DEFAULT_PERIODIC_INTERVAL: Duration = Duration::from_secs(300);
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub const SYNC_LIBRARY_UPDATED_EVENT: &str = "sync:library-updated";
pub const SYNC_STATUS_CHANGED_EVENT: &str = "sync:status-changed";

/// Timing configuration for `SyncWorker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncWorkerConfig {
    /// Sliding debounce delay for coalescing bursts of rapid local edits.
    pub local_edit_debounce: Duration,
    /// Hard upper bound from the first edit in a continuous burst before
    /// publishing anyway so rapid edits stay bounded.
    pub local_edit_max_delay: Duration,
    /// Interval between periodic reconciliation sweeps (catches lost
    /// notifications, delayed iCloud confirmations, and backed-off downloads).
    pub periodic_interval: Duration,
    /// Maximum time `shutdown()` waits for an active pass to settle before
    /// returning to keep app quit bounded.
    pub shutdown_timeout: Duration,
    /// Schedule an immediate `ReconcileTrigger::Launch` pass when attaching.
    pub run_launch_pass: bool,
}

impl Default for SyncWorkerConfig {
    fn default() -> Self {
        Self {
            local_edit_debounce: DEFAULT_LOCAL_EDIT_DEBOUNCE,
            local_edit_max_delay: DEFAULT_LOCAL_EDIT_MAX_DELAY,
            periodic_interval: DEFAULT_PERIODIC_INTERVAL,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            run_launch_pass: true,
        }
    }
}

/// Provider interface required by `SyncWorker` (implemented for any
/// `IcloudProvider<B: IcloudSystemBackend>`).
pub trait SyncWorkerProvider: SyncObjectProvider + Send + 'static {
    fn provider_name(&self) -> &'static str;
    fn verify_account_live(&self) -> Result<(), IcloudError>;
    fn cancellation_flag(&self) -> Arc<AtomicBool>;
    fn cancel_transfers(&self);
    fn reset_cancellation(&self);
    fn start_system_observers(
        &self,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError>;
    /// Verify the bound account against `secrets.db` and pause `sync_destinations`
    /// atomically on sign-out or mismatch.
    fn verify_or_pause_account_in_db(
        &self,
        db: &Db,
        secrets: &Secrets,
        token: &BindingToken,
    ) -> Result<AccountVerification, IcloudError>;
}

impl<B: IcloudSystemBackend> SyncWorkerProvider for IcloudProvider<B> {
    fn provider_name(&self) -> &'static str {
        ICLOUD_PROVIDER_NAME
    }

    fn verify_account_live(&self) -> Result<(), IcloudError> {
        IcloudProvider::verify_account_live(self)
    }

    fn cancellation_flag(&self) -> Arc<AtomicBool> {
        IcloudProvider::cancellation_flag(self)
    }

    fn cancel_transfers(&self) {
        self.cancel();
    }

    fn reset_cancellation(&self) {
        IcloudProvider::reset_cancellation(self);
    }

    fn start_system_observers(
        &self,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
        self.backend()
            .start_observers(self.container_root(), on_account_change, on_remote_change)
    }

    fn verify_or_pause_account_in_db(
        &self,
        db: &Db,
        secrets: &Secrets,
        token: &BindingToken,
    ) -> Result<AccountVerification, IcloudError> {
        verify_or_pause_bound_account(db, secrets, self.backend().as_ref(), &token.destination)
    }
}

struct DynWorkerProviderRef<'a>(&'a mut dyn SyncWorkerProvider);

impl SyncObjectProvider for DynWorkerProviderRef<'_> {
    fn put_immutable(
        &mut self,
        key: &crate::sync::format::ObjectKey,
        bytes: &[u8],
    ) -> crate::sync::publish::ProviderResult<crate::sync::publish::PutOutcome> {
        self.0.put_immutable(key, bytes)
    }

    fn put_immutable_file(
        &mut self,
        key: &crate::sync::format::ObjectKey,
        path: &std::path::Path,
        expected: &crate::sync::publish::ObjectMeta,
    ) -> crate::sync::publish::ProviderResult<crate::sync::publish::PutOutcome> {
        self.0.put_immutable_file(key, path, expected)
    }

    fn confirmation_status(
        &self,
        key: &crate::sync::format::ObjectKey,
    ) -> crate::sync::publish::ProviderResult<crate::sync::publish::ConfirmationStatus> {
        self.0.confirmation_status(key)
    }

    fn head(
        &self,
        key: &crate::sync::format::ObjectKey,
    ) -> crate::sync::publish::ProviderResult<Option<crate::sync::publish::ObjectMeta>> {
        self.0.head(key)
    }

    fn get(
        &self,
        key: &crate::sync::format::ObjectKey,
    ) -> crate::sync::publish::ProviderResult<Vec<u8>> {
        self.0.get(key)
    }

    fn get_to_file(
        &self,
        key: &crate::sync::format::ObjectKey,
        dest: &std::path::Path,
    ) -> crate::sync::publish::ProviderResult<u64> {
        self.0.get_to_file(key, dest)
    }

    fn list_prefix(
        &self,
        prefix: &str,
    ) -> crate::sync::publish::ProviderResult<Vec<crate::sync::publish::ObjectSummary>> {
        self.0.list_prefix(prefix)
    }

    fn delete(
        &mut self,
        key: &crate::sync::format::ObjectKey,
    ) -> crate::sync::publish::ProviderResult<bool> {
        self.0.delete(key)
    }

    fn verify_complete_writer_manifest_coverage(
        &self,
        writer_prefix: &str,
        visible_confirmed_manifests: &std::collections::BTreeMap<
            crate::sync::format::ObjectKey,
            crate::sync::publish::ObjectMeta,
        >,
        accounted_staged_manifests: &std::collections::BTreeMap<
            crate::sync::format::ObjectKey,
            crate::sync::publish::ObjectMeta,
        >,
    ) -> crate::sync::publish::ProviderResult<bool> {
        self.0.verify_complete_writer_manifest_coverage(
            writer_prefix,
            visible_confirmed_manifests,
            accounted_staged_manifests,
        )
    }

    fn has_unresolved_placeholders(&self, library_prefix: &str) -> bool {
        self.0.has_unresolved_placeholders(library_prefix)
    }

    fn discover_sibling_libraries(&self) -> crate::sync::publish::ProviderResult<Vec<LibraryId>> {
        self.0.discover_sibling_libraries()
    }
}

/// Sanitized worker lifecycle state (never leaks paths, tokens, or personal data).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Disabled,
    Idle,
    Syncing,
    PendingConfirmation,
    AmbiguousSiblings,
    PausedAccountMismatch,
    PausedUnsupported,
    Disconnected,
    Error,
}

/// Redacted, IPC-safe snapshot of the background sync worker status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncWorkerStatus {
    pub state: WorkerState,
    pub provider: Option<String>,
    pub library_id: Option<String>,
    pub verified_complete: bool,
    pub last_verified_sync_at: Option<i64>,
    pub last_trigger: Option<String>,
    pub sibling_library_ids: Vec<String>,
    pub has_unresolved_placeholders: bool,
    pub completed_passes: u64,
    pub last_error_code: Option<String>,
}

impl Default for SyncWorkerStatus {
    fn default() -> Self {
        Self {
            state: WorkerState::Disabled,
            provider: None,
            library_id: None,
            verified_complete: false,
            last_verified_sync_at: None,
            last_trigger: None,
            sibling_library_ids: Vec::new(),
            has_unresolved_placeholders: false,
            completed_passes: 0,
            last_error_code: None,
        }
    }
}

/// Redacted IPC payload emitted on `sync:library-updated` containing ONLY
/// affected entity IDs (never filesystem paths, content, or tokens).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AffectedIdsEventPayload {
    pub book_ids: Vec<String>,
    pub highlight_ids: Vec<String>,
    pub bookmark_ids: Vec<String>,
    pub vocab_ids: Vec<String>,
    pub collection_ids: Vec<String>,
    pub chat_ids: Vec<String>,
    pub cover_book_ids: Vec<String>,
    pub book_file_ids: Vec<String>,
}

impl From<&AffectedIds> for AffectedIdsEventPayload {
    fn from(a: &AffectedIds) -> Self {
        Self {
            book_ids: a.book_ids.iter().cloned().collect(),
            highlight_ids: a.highlight_ids.iter().cloned().collect(),
            bookmark_ids: a.bookmark_ids.iter().cloned().collect(),
            vocab_ids: a.vocab_ids.iter().cloned().collect(),
            collection_ids: a.collection_ids.iter().cloned().collect(),
            chat_ids: a.chat_ids.iter().cloned().collect(),
            cover_book_ids: a.cover_book_ids.iter().cloned().collect(),
            book_file_ids: a.book_file_ids.iter().cloned().collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    NotRunning,
    Clean,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushOutcome {
    NotRunning,
    Completed(SyncWorkerStatus),
    TimedOut(SyncWorkerStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PendingTrigger {
    AccountCheck,
    ManualRetry,
    ManualFlush,
    Repair,
    Launch,
    Resume,
    RemoteNotification,
    McpNotify,
    Periodic,
}

impl PendingTrigger {
    fn to_reconcile_trigger(self) -> ReconcileTrigger {
        match self {
            Self::Launch => ReconcileTrigger::Launch,
            Self::Resume => ReconcileTrigger::Resume,
            Self::RemoteNotification => ReconcileTrigger::RemoteNotification,
            Self::McpNotify => ReconcileTrigger::McpNotify,
            Self::Periodic => ReconcileTrigger::Periodic,
            Self::ManualFlush | Self::ManualRetry | Self::AccountCheck => ReconcileTrigger::Manual,
            Self::Repair => ReconcileTrigger::Repair,
        }
    }
}

struct ActiveRuntime {
    token: BindingToken,
    provider: Arc<Mutex<Box<dyn SyncWorkerProvider>>>,
    cancel_flag: Arc<AtomicBool>,
    observers: Option<Box<dyn IcloudObserverHandle>>,
    stop_flag: Arc<AtomicBool>,
    worker_exited: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct SignalState {
    active_session_gen: Option<u64>,
    stop_requested: bool,
    paused_for_account: bool,
    paused_for_unsupported: bool,
    pending_triggers: BTreeSet<PendingTrigger>,
    local_edit_first_at: Option<Instant>,
    local_edit_last_at: Option<Instant>,
    flush_request_epoch: u64,
    completed_flush_epoch: u64,
    active_passes: usize,
    peak_concurrent_passes: usize,
}

/// Single controlled background sync worker owned by `Core`.
pub struct SyncWorker {
    db: Db,
    secrets: Arc<Secrets>,
    host: Arc<dyn ShellHost>,
    is_dev: bool,
    session_counter: Arc<AtomicU64>,
    signals: Arc<(Mutex<SignalState>, Condvar)>,
    status: Arc<Mutex<SyncWorkerStatus>>,
    last_report: Arc<Mutex<Option<ReconcileReport>>>,
    runtime: Mutex<Option<ActiveRuntime>>,
}

impl SyncWorker {
    /// Construct a dormant (disabled-by-default) worker. Spawns zero threads
    /// and makes zero Apple or cloud API calls.
    pub fn new_dormant(
        db: Db,
        secrets: Arc<Secrets>,
        host: Arc<dyn ShellHost>,
        is_dev: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            secrets,
            host,
            is_dev,
            session_counter: Arc::new(AtomicU64::new(0)),
            signals: Arc::new((Mutex::new(SignalState::default()), Condvar::new())),
            status: Arc::new(Mutex::new(SyncWorkerStatus::default())),
            last_report: Arc::new(Mutex::new(None)),
            runtime: Mutex::new(None),
        })
    }

    pub fn is_dev(&self) -> bool {
        self.is_dev
    }

    pub fn is_active(&self) -> bool {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn status(&self) -> SyncWorkerStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn last_report(&self) -> Option<ReconcileReport> {
        self.last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn peak_concurrent_passes(&self) -> usize {
        self.signals
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peak_concurrent_passes
    }

    /// Attach a bound provider and start the single controlled background
    /// worker thread.
    ///
    /// Production macOS callers MUST have already satisfied `IcloudConsent`
    /// with `PROVIDER_MANAGED_DISCLOSURE_ID` and `!is_dev`; this method also
    /// verifies `consent` before activating a `PublicationRuntimeMode::Production`
    /// session. Never exposed to renderer IPC, UI, env vars, or URLs in M4b.
    pub fn attach<P: SyncWorkerProvider>(
        self: &Arc<Self>,
        token: BindingToken,
        runtime_mode: PublicationRuntimeMode,
        consent: &IcloudConsent,
        provider: P,
        config: SyncWorkerConfig,
    ) -> Result<u64, IcloudError> {
        if runtime_mode == PublicationRuntimeMode::Production
            && !consent.has_provider_managed_disclosure()
        {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        // Double-check the destination is actively bound in SQLite.
        let dest_row = load_destination(&self.db, &token.destination)
            .map_err(|_| IcloudError::DurableState {
                code: "load_destination_failed".to_string(),
            })?
            .ok_or_else(|| IcloudError::DurableState {
                code: "destination_not_bound".to_string(),
            })?;
        if !dest_row.is_active
            || dest_row.status != DestinationStatus::Active
            || dest_row.binding_epoch != token.binding_epoch
        {
            return Err(IcloudError::DurableState {
                code: "stale_binding_on_attach".to_string(),
            });
        }

        // Verify live account immediately before starting observers or worker.
        provider.verify_account_live()?;

        // Stop any prior runtime cleanly first so at most ONE worker runs.
        let _ = self.stop_runtime_inner(config.shutdown_timeout);

        let session_gen = self.session_counter.fetch_add(1, Ordering::AcqRel) + 1;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_exited = Arc::new((Mutex::new(false), Condvar::new()));

        let provider_name = provider.provider_name().to_string();
        let library_id_str = token.destination.library_id.as_str().to_string();

        // Register system observers (account change + remote updates) bound to
        // THIS exact `session_gen` so stale callbacks invalidate immediately.
        let account_worker = Arc::downgrade(self);
        let account_session_gen = session_gen;
        let on_account_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(worker) = account_worker.upgrade() {
                worker.handle_account_notification_for_session(account_session_gen);
            }
        });

        let remote_worker = Arc::downgrade(self);
        let remote_session_gen = session_gen;
        let on_remote_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(worker) = remote_worker.upgrade() {
                worker.handle_remote_notification_for_session(remote_session_gen);
            }
        });

        let observers = provider.start_system_observers(on_account_change, on_remote_change)?;
        let cancel_flag = provider.cancellation_flag();
        let provider_box: Arc<Mutex<Box<dyn SyncWorkerProvider>>> =
            Arc::new(Mutex::new(Box::new(provider)));

        {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            sig.active_session_gen = Some(session_gen);
            sig.stop_requested = false;
            sig.paused_for_account = false;
            sig.paused_for_unsupported = false;
            sig.pending_triggers.clear();
            sig.local_edit_first_at = None;
            sig.local_edit_last_at = None;
            if config.run_launch_pass {
                sig.pending_triggers.insert(PendingTrigger::Launch);
            }
            cvar.notify_all();
        }

        {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Idle;
            st.provider = Some(provider_name);
            st.library_id = Some(library_id_str);
            st.last_error_code = None;
            st.sibling_library_ids.clear();
            st.has_unresolved_placeholders = false;
        }

        let worker_arc = Arc::clone(self);
        let thread_provider = Arc::clone(&provider_box);
        let thread_token = token.clone();
        let thread_config = config.clone();
        let thread_stop = Arc::clone(&stop_flag);
        let thread_exited = Arc::clone(&worker_exited);

        let handle = std::thread::Builder::new()
            .name("quill-sync-worker".into())
            .spawn(move || {
                worker_arc.run_loop(
                    session_gen,
                    thread_token,
                    runtime_mode,
                    thread_provider,
                    thread_config,
                    thread_stop,
                );
                let (ex_lock, ex_cvar) = &*thread_exited;
                let mut done = ex_lock.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
                ex_cvar.notify_all();
            })
            .map_err(|_| IcloudError::Io {
                code: "sync_worker_spawn_failed".to_string(),
            })?;

        let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        *rt_guard = Some(ActiveRuntime {
            token,
            provider: provider_box,
            cancel_flag,
            observers: Some(observers),
            stop_flag,
            worker_exited,
            thread: Some(handle),
        });

        Ok(session_gen)
    }

    /// Notify the worker that a local synced edit committed in SQLite.
    /// Fast no-op when sync is disabled/paused. Rapid edits coalesce with
    /// `local_edit_debounce` bounded by `local_edit_max_delay`.
    pub fn notify_local_edit(&self) {
        let (lock, cvar) = &*self.signals;
        let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
        if sig.active_session_gen.is_none()
            || sig.stop_requested
            || sig.paused_for_account
            || sig.paused_for_unsupported
        {
            return;
        }
        let now = Instant::now();
        sig.local_edit_first_at.get_or_insert(now);
        sig.local_edit_last_at = Some(now);
        cvar.notify_all();
    }

    /// Notify the worker that `.mcp-notify` changed (standalone MCP write).
    /// Fast no-op when sync is disabled/paused.
    pub fn notify_mcp_change(&self) {
        self.enqueue_trigger(PendingTrigger::McpNotify);
    }

    /// Notify the worker that the host machine woke from sleep or resumed.
    /// Fast no-op when sync is disabled.
    pub fn notify_host_resume(&self) {
        self.enqueue_trigger(PendingTrigger::Resume);
    }

    /// Deliver an external/observer remote notification stamped with
    /// `session_gen`. Stale notifications from prior sessions are dropped
    /// before touching SQLite or waking the worker.
    pub fn handle_remote_notification_for_session(&self, session_gen: u64) -> bool {
        let (lock, cvar) = &*self.signals;
        let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
        if sig.active_session_gen != Some(session_gen)
            || sig.stop_requested
            || sig.paused_for_account
            || sig.paused_for_unsupported
        {
            return false;
        }
        sig.pending_triggers
            .insert(PendingTrigger::RemoteNotification);
        cvar.notify_all();
        true
    }

    /// Deliver an account-change notification stamped with `session_gen`.
    /// Stale notifications from prior sessions are ignored.
    pub fn handle_account_notification_for_session(&self, session_gen: u64) -> bool {
        let (lock, cvar) = &*self.signals;
        let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
        if sig.active_session_gen != Some(session_gen) || sig.stop_requested {
            return false;
        }
        sig.pending_triggers.insert(PendingTrigger::AccountCheck);
        cvar.notify_all();
        true
    }

    /// Trigger an immediate non-blocking manual sync (bypasses local-edit
    /// debounce).
    pub fn trigger_manual_sync(&self) {
        self.enqueue_trigger(PendingTrigger::ManualFlush);
    }

    /// Trigger an immediate manual retry (bypasses local-edit debounce and
    /// download retry backoff).
    pub fn trigger_manual_retry(&self) {
        self.enqueue_trigger(PendingTrigger::ManualRetry);
    }

    /// Trigger a local integrity repair pass.
    pub fn trigger_repair(&self) {
        self.enqueue_trigger(PendingTrigger::Repair);
    }

    /// Bypass coalescing debounce and wait (up to `timeout`) for a full pass
    /// that started AFTER this call to complete. Guarantees final local edits
    /// already committed to SQLite are observed by that pass.
    pub fn flush_now(&self, timeout: Duration, force_retry: bool) -> FlushOutcome {
        let target_epoch = {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            if sig.active_session_gen.is_none() || sig.stop_requested {
                return FlushOutcome::NotRunning;
            }
            if sig.paused_for_account || sig.paused_for_unsupported {
                return FlushOutcome::Completed(self.status());
            }
            sig.flush_request_epoch = sig.flush_request_epoch.saturating_add(1);
            sig.pending_triggers.insert(if force_retry {
                PendingTrigger::ManualRetry
            } else {
                PendingTrigger::ManualFlush
            });
            sig.local_edit_first_at = None;
            sig.local_edit_last_at = None;
            let target = sig.flush_request_epoch;
            cvar.notify_all();
            target
        };

        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.signals;
        let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if sig.completed_flush_epoch >= target_epoch
                || sig.active_session_gen.is_none()
                || sig.stop_requested
                || sig.paused_for_account
                || sig.paused_for_unsupported
            {
                drop(sig);
                return FlushOutcome::Completed(self.status());
            }
            let now = Instant::now();
            if now >= deadline {
                drop(sig);
                return FlushOutcome::TimedOut(self.status());
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, res) = cvar
                .wait_timeout(sig, wait)
                .unwrap_or_else(|e| e.into_inner());
            sig = guard;
            if res.timed_out() && sig.completed_flush_epoch < target_epoch {
                drop(sig);
                return FlushOutcome::TimedOut(self.status());
            }
        }
    }

    /// Cancel active provider downloads immediately (even while a pass holds
    /// the provider mutex) without disconnecting the destination.
    pub fn cancel_in_flight_transfers(&self) {
        let rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref rt) = *rt_guard {
            rt.cancel_flag.store(true, Ordering::Release);
            if let Ok(prov) = rt.provider.try_lock() {
                prov.cancel_transfers();
            }
        }
    }

    /// Disconnect the active destination cleanly: invalidates callbacks,
    /// cancels in-flight transfers, tears down native observers, joins the
    /// worker thread within `timeout`, and calls M3b `disconnect_destination`
    /// while preserving local files and history.
    pub fn disconnect(&self, timeout: Duration) -> Result<ShutdownOutcome, IcloudError> {
        let token_opt = {
            let rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt_guard.as_ref().map(|rt| rt.token.clone())
        };
        let outcome = self.stop_runtime_inner(timeout);
        if let Some(token) = token_opt {
            // Disconnect in SQLite (may already be paused/disconnected if
            // account changed right before disconnect).
            match disconnect_destination(&self.db, &token) {
                Ok(()) => {}
                Err(DurablePublishError::StaleBinding { .. }) => {}
                Err(other) => {
                    return Err(IcloudError::DurableState {
                        code: super::icloud::sanitize_detail(&other.to_string()),
                    });
                }
            }
        }
        {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Disconnected;
            st.verified_complete = false;
            st.last_error_code = None;
            st.sibling_library_ids.clear();
            st.has_unresolved_placeholders = false;
        }
        self.emit_status_snapshot();
        Ok(outcome)
    }

    /// Bounded shutdown invoked from `Core::shutdown()` AFTER
    /// `Core::flush_pending_writes()` has committed the final local reading
    /// position durably in SQLite. Never hangs app quit on slow cloud I/O.
    pub fn shutdown(&self, timeout: Duration) -> ShutdownOutcome {
        let outcome = self.stop_runtime_inner(timeout);
        if outcome != ShutdownOutcome::NotRunning {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Disabled;
        }
        outcome
    }

    fn enqueue_trigger(&self, trigger: PendingTrigger) {
        let (lock, cvar) = &*self.signals;
        let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
        if sig.active_session_gen.is_none()
            || sig.stop_requested
            || sig.paused_for_account
            || sig.paused_for_unsupported
        {
            return;
        }
        sig.pending_triggers.insert(trigger);
        cvar.notify_all();
    }

    fn stop_runtime_inner(&self, timeout: Duration) -> ShutdownOutcome {
        let mut rt = {
            let mut guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        let Some(ref mut active) = rt else {
            return ShutdownOutcome::NotRunning;
        };

        // 1. Invalidate session generation immediately so no callback can commit
        //    or emit events after this instant.
        self.session_counter.fetch_add(1, Ordering::AcqRel);
        active.stop_flag.store(true, Ordering::Release);

        // 2. Wake the worker loop and mark stop requested.
        {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            sig.active_session_gen = None;
            sig.stop_requested = true;
            sig.pending_triggers.clear();
            sig.local_edit_first_at = None;
            sig.local_edit_last_at = None;
            cvar.notify_all();
        }

        // 3. Cancel in-flight transfers IMMEDIATELY via the lock-free atomic
        //    flag (works even while an active pass holds `provider` mutex!),
        //    plus clear scheduler state when uncontended.
        active.cancel_flag.store(true, Ordering::Release);
        if let Ok(prov) = active.provider.try_lock() {
            prov.cancel_transfers();
        }

        // 4. Tear down native run-loop observers cleanly.
        if let Some(obs) = active.observers.take() {
            obs.stop();
        }

        // 5. Wait up to `timeout` for the worker thread to finish cleanly.
        let deadline = Instant::now() + timeout;
        let (ex_lock, ex_cvar) = &*active.worker_exited;
        let mut exited = ex_lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*exited {
            let now = Instant::now();
            if now >= deadline {
                return ShutdownOutcome::TimedOut;
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, res) = ex_cvar
                .wait_timeout(exited, wait)
                .unwrap_or_else(|e| e.into_inner());
            exited = guard;
            if res.timed_out() && !*exited {
                return ShutdownOutcome::TimedOut;
            }
        }
        drop(exited);

        if let Some(handle) = active.thread.take() {
            let _ = handle.join();
        }
        ShutdownOutcome::Clean
    }

    fn is_session_current(&self, session_gen: u64, stop_flag: &AtomicBool) -> bool {
        !stop_flag.load(Ordering::Acquire)
            && self.session_counter.load(Ordering::Acquire) == session_gen
    }

    fn run_loop(
        &self,
        session_gen: u64,
        token: BindingToken,
        runtime_mode: PublicationRuntimeMode,
        provider: Arc<Mutex<Box<dyn SyncWorkerProvider>>>,
        config: SyncWorkerConfig,
        stop_flag: Arc<AtomicBool>,
    ) {
        let mut next_periodic = Instant::now() + config.periodic_interval;

        loop {
            // Wait for the next trigger, coalesced local-edit deadline,
            // periodic sweep, or shutdown signal.
            let next_job: Option<(PendingTrigger, u64, bool)> = {
                let (lock, cvar) = &*self.signals;
                let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if stop_flag.load(Ordering::Acquire)
                        || sig.stop_requested
                        || sig.active_session_gen != Some(session_gen)
                    {
                        break None;
                    }

                    // Priority 1: Account identity checks ALWAYS run even if paused!
                    if sig.pending_triggers.remove(&PendingTrigger::AccountCheck) {
                        let epoch = sig.flush_request_epoch;
                        break Some((PendingTrigger::AccountCheck, epoch, false));
                    }

                    if sig.paused_for_account || sig.paused_for_unsupported {
                        sig = cvar.wait(sig).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }

                    // Priority 2: Immediate triggers (ManualRetry, ManualFlush, Repair, Launch, Resume, RemoteNotification, McpNotify, Periodic).
                    if let Some(trigger) = sig.pending_triggers.pop_first() {
                        let force_retry = matches!(
                            trigger,
                            PendingTrigger::ManualRetry | PendingTrigger::Repair
                        );
                        // Clear any queued local-edit timer since this full pass
                        // will publish every already-committed dirty revision!
                        sig.local_edit_first_at = None;
                        sig.local_edit_last_at = None;
                        let epoch = sig.flush_request_epoch;
                        break Some((trigger, epoch, force_retry));
                    }

                    // Priority 3: Coalesced local edit timer (bounded by BOTH
                    // `local_edit_debounce` after last edit AND
                    // `local_edit_max_delay` after first edit in burst).
                    let now = Instant::now();
                    let local_deadline = match (sig.local_edit_first_at, sig.local_edit_last_at) {
                        (Some(first), Some(last)) => {
                            let debounce_due = last + config.local_edit_debounce;
                            let max_due = first + config.local_edit_max_delay;
                            Some(debounce_due.min(max_due))
                        }
                        _ => None,
                    };

                    if let Some(due) = local_deadline {
                        if now >= due {
                            sig.local_edit_first_at = None;
                            sig.local_edit_last_at = None;
                            let epoch = sig.flush_request_epoch;
                            break Some((PendingTrigger::ManualFlush, epoch, false));
                        }
                    }

                    // Priority 4: Periodic timer.
                    if now >= next_periodic {
                        let epoch = sig.flush_request_epoch;
                        break Some((PendingTrigger::Periodic, epoch, false));
                    }

                    // Sleep until earliest deadline or signal wakeup.
                    let wake_at = match local_deadline {
                        Some(d) => d.min(next_periodic),
                        None => next_periodic,
                    };
                    let wait = wake_at.saturating_duration_since(now);
                    let (guard, _) = cvar
                        .wait_timeout(sig, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    sig = guard;
                }
            };

            let Some((trigger, flush_epoch, force_retry)) = next_job else {
                break;
            };

            if !self.is_session_current(session_gen, &stop_flag) {
                break;
            }

            // Track active pass concurrency invariant (must never exceed 1!).
            {
                let (lock, _) = &*self.signals;
                let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                sig.active_passes += 1;
                sig.peak_concurrent_passes = sig.peak_concurrent_passes.max(sig.active_passes);
            }

            let should_continue = self.execute_single_pass(
                session_gen,
                &token,
                runtime_mode,
                &provider,
                trigger,
                force_retry,
                &stop_flag,
            );

            {
                let (lock, cvar) = &*self.signals;
                let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                sig.active_passes = sig.active_passes.saturating_sub(1);
                if flush_epoch > sig.completed_flush_epoch {
                    sig.completed_flush_epoch = flush_epoch;
                }
                cvar.notify_all();
            }

            next_periodic = Instant::now() + config.periodic_interval;

            if !should_continue || !self.is_session_current(session_gen, &stop_flag) {
                break;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_single_pass(
        &self,
        session_gen: u64,
        token: &BindingToken,
        runtime_mode: PublicationRuntimeMode,
        provider_mutex: &Arc<Mutex<Box<dyn SyncWorkerProvider>>>,
        trigger: PendingTrigger,
        force_retry: bool,
        stop_flag: &AtomicBool,
    ) -> bool {
        if !self.is_session_current(session_gen, stop_flag) {
            return false;
        }

        // Step 1: Verify live account token via native object equality BEFORE
        // running reconciliation or publishing.
        let mut prov = provider_mutex.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_session_current(session_gen, stop_flag) {
            return false;
        }
        if force_retry {
            prov.reset_cancellation();
        }

        match prov.verify_or_pause_account_in_db(&self.db, &self.secrets, token) {
            Ok(AccountVerification::Matched) => {
                if trigger == PendingTrigger::AccountCheck {
                    return true;
                }
            }
            Ok(AccountVerification::SignedOut | AccountVerification::MismatchedAccount) => {
                prov.cancel_transfers();
                self.pause_worker_for_account_mismatch(session_gen);
                return false;
            }
            Err(IcloudError::AccountSignedOut | IcloudError::AccountMismatch) => {
                let _ = handle_account_change(&self.db, prov.provider_name(), None);
                prov.cancel_transfers();
                self.pause_worker_for_account_mismatch(session_gen);
                return false;
            }
            Err(err) => {
                self.update_error_status(session_gen, stop_flag, err.category_code());
                return true;
            }
        }

        // Mark `Syncing`.
        if self.is_session_current(session_gen, stop_flag) {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Syncing;
            st.last_trigger = Some(trigger.to_reconcile_trigger().as_str().to_string());
        }

        let options = ReconcileOptions {
            observed_account_id: Some(token.destination.account_id.clone()),
            now_ms: None,
            force_retry_failed: force_retry,
            retry_cancelled: false,
            verify_local_integrity: true,
        };

        // Run M3c end-to-end reconciliation OUTSIDE UI thread and OUTSIDE
        // SQLite write locks around provider I/O!
        let mut prov_ref = DynWorkerProviderRef(&mut **prov);
        let rec_res = reconcile(
            &self.db,
            token,
            runtime_mode,
            &mut prov_ref,
            trigger.to_reconcile_trigger(),
            &options,
        );

        // Re-check session validity AND live account BEFORE dispatching any
        // host event or claiming completion!
        if !self.is_session_current(session_gen, stop_flag) {
            return false;
        }
        if prov.verify_account_live().is_err() {
            let _ = prov.verify_or_pause_account_in_db(&self.db, &self.secrets, token);
            prov.cancel_transfers();
            self.pause_worker_for_account_mismatch(session_gen);
            return false;
        }

        match rec_res {
            Ok(report) => {
                let next_state = if !report.sibling_libraries.is_empty() {
                    WorkerState::AmbiguousSiblings
                } else if report.verified_complete {
                    WorkerState::Idle
                } else if matches!(
                    report.publish,
                    PublishCycleOutcome::StagedPendingConfirmation { .. }
                ) || report.has_unresolved_placeholders
                {
                    WorkerState::PendingConfirmation
                } else {
                    WorkerState::Idle
                };

                let sibling_ids: Vec<String> = report
                    .sibling_libraries
                    .iter()
                    .map(|l| l.as_str().to_string())
                    .collect();
                let affected = report.affected.clone();
                let has_unresolved = report.has_unresolved_placeholders;
                let verified_complete = report.verified_complete;
                let last_verified_sync_at = report.last_verified_sync_at;
                let trigger_str = report.trigger.as_str().to_string();

                {
                    let mut last_rep = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
                    *last_rep = Some(report);
                }

                let should_emit = self.is_session_current(session_gen, stop_flag)
                    && self.is_binding_still_active(token);
                if should_emit && !affected.is_empty() {
                    let payload = AffectedIdsEventPayload::from(&affected);
                    self.host.emit_json(SYNC_LIBRARY_UPDATED_EVENT, &payload);
                }

                let snapshot = {
                    let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    st.state = next_state;
                    st.verified_complete = verified_complete;
                    st.last_verified_sync_at = last_verified_sync_at;
                    st.last_trigger = Some(trigger_str);
                    st.sibling_library_ids = sibling_ids;
                    st.has_unresolved_placeholders = has_unresolved;
                    st.completed_passes = st.completed_passes.saturating_add(1);
                    st.last_error_code = if !st.sibling_library_ids.is_empty() {
                        Some("ambiguous_sibling_libraries".to_string())
                    } else if has_unresolved {
                        Some("placeholder_pending".to_string())
                    } else {
                        None
                    };
                    st.clone()
                };

                // Re-verify active binding & session generation right before
                // host dispatch so invalidated callbacks NEVER dispatch!
                if should_emit
                    && self.is_session_current(session_gen, stop_flag)
                    && self.is_binding_still_active(token)
                {
                    self.host.emit_json(SYNC_STATUS_CHANGED_EVENT, &snapshot);
                }
                true
            }
            Err(ReconcileError::RemoteFormatUnsupported { .. }) => {
                {
                    let (lock, cvar) = &*self.signals;
                    let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                    sig.paused_for_unsupported = true;
                    cvar.notify_all();
                }
                if self.is_session_current(session_gen, stop_flag) {
                    let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    st.state = WorkerState::PausedUnsupported;
                    st.verified_complete = false;
                    st.completed_passes = st.completed_passes.saturating_add(1);
                    st.last_error_code = Some("remote_format_unsupported".to_string());
                }
                self.emit_status_snapshot();
                false
            }
            Err(ReconcileError::Publish(DurablePublishError::AccountMismatch { .. })) => {
                let _ = prov.verify_or_pause_account_in_db(&self.db, &self.secrets, token);
                prov.cancel_transfers();
                self.pause_worker_for_account_mismatch(session_gen);
                false
            }
            Err(ReconcileError::Publish(DurablePublishError::StaleBinding { .. }))
            | Err(ReconcileError::Publish(DurablePublishError::StaleCallback { .. }))
            | Err(ReconcileError::StaleCallback { .. }) => {
                // Binding invalidated concurrently; exit cleanly without emitting.
                false
            }
            Err(other) => {
                let code = classify_reconcile_error_code(&other);
                self.update_error_status(session_gen, stop_flag, code);
                true
            }
        }
    }

    fn pause_worker_for_account_mismatch(&self, session_gen: u64) {
        self.session_counter.fetch_add(1, Ordering::AcqRel);
        {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            if sig.active_session_gen == Some(session_gen) {
                sig.paused_for_account = true;
                sig.pending_triggers.clear();
                sig.local_edit_first_at = None;
                sig.local_edit_last_at = None;
            }
            cvar.notify_all();
        }
        {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::PausedAccountMismatch;
            st.verified_complete = false;
            st.last_error_code = Some("account_mismatch".to_string());
        }
        self.emit_status_snapshot();
    }

    fn update_error_status(&self, session_gen: u64, stop_flag: &AtomicBool, code: &str) {
        if !self.is_session_current(session_gen, stop_flag) {
            return;
        }
        let snapshot = {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Error;
            st.verified_complete = false;
            st.completed_passes = st.completed_passes.saturating_add(1);
            st.last_error_code = Some(code.to_string());
            st.clone()
        };
        if self.is_session_current(session_gen, stop_flag) {
            self.host.emit_json(SYNC_STATUS_CHANGED_EVENT, &snapshot);
        }
    }

    fn is_binding_still_active(&self, token: &BindingToken) -> bool {
        load_destination(&self.db, &token.destination)
            .ok()
            .flatten()
            .is_some_and(|row| {
                row.is_active
                    && row.status == DestinationStatus::Active
                    && row.binding_epoch == token.binding_epoch
            })
    }

    fn emit_status_snapshot(&self) {
        let snapshot = self.status();
        self.host.emit_json(SYNC_STATUS_CHANGED_EVENT, &snapshot);
    }
}

fn classify_reconcile_error_code(err: &ReconcileError) -> &'static str {
    let raw = err.to_string().to_ascii_lowercase();
    if raw.contains("quota_exceeded") {
        "quota_exceeded"
    } else if raw.contains("offline") {
        "offline"
    } else if raw.contains("low_disk_space") {
        "low_disk_space"
    } else if raw.contains("placeholder_pending") {
        "placeholder_pending"
    } else if raw.contains("coordinator_failed") {
        "coordinator_failed"
    } else if raw.contains("account_mismatch") || raw.contains("account_signed_out") {
        "account_mismatch"
    } else if raw.contains("cancelled") {
        "cancelled"
    } else if raw.contains("unresolved_conflict") {
        "unresolved_conflict"
    } else if matches!(err, ReconcileError::Format(_)) {
        "format_error"
    } else if matches!(err, ReconcileError::Provider(_)) {
        "provider_transient"
    } else {
        "reconcile_error"
    }
}

/// Helper verifying that `consent` satisfies M4b's activation boundary for
/// macOS production iCloud attachment (`!is_dev`, macOS, explicit disclosure).
pub fn validate_production_icloud_activation(
    is_dev: bool,
    consent: &IcloudConsent,
    library_id: &LibraryId,
) -> Result<(), IcloudError> {
    if is_dev {
        return Err(IcloudError::RefusedInDev);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (consent, library_id);
        return Err(IcloudError::UnsupportedPlatform);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = library_id;
        if !consent.has_provider_managed_disclosure() {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        if !crate::sync::icloud_probe::is_expected_mac_bundle() {
            return Err(IcloudError::RefusedUnbundled);
        }
        Ok(())
    }
}
