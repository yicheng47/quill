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
use crate::sync::format::{LibraryId, ProtectionMode};
use crate::sync::icloud::{
    verify_or_pause_exact_binding, AccountVerification, IcloudConsent, IcloudError,
    IcloudObserverHandle, IcloudProvider, IcloudSystemBackend, ICLOUD_PROVIDER_NAME,
};
use crate::sync::publish::{
    disconnect_destination, disconnect_paused_destination, load_destination,
    pause_binding_for_account_change, BindingToken, DestinationKey, DestinationStatus,
    DurablePublishError, PublishCycleOutcome, PublicationRuntimeMode, SyncObjectProvider,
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
    fn bound_library_id(&self) -> &LibraryId;
    fn is_native_production_backend(&self) -> bool;
    fn verify_account_live(&self) -> Result<(), IcloudError>;
    fn cancellation_flag(&self) -> Arc<AtomicBool>;
    fn cancel_transfers(&self);
    fn reset_cancellation(&self);
    fn set_force_download_retry(&self, force: bool);
    /// Lock-free account checker closure safe to invoke from observer callbacks
    /// even while a reconciliation pass holds the provider mutex.
    fn account_checker(&self)
        -> Arc<dyn Fn() -> Result<AccountVerification, IcloudError> + Send + Sync>;
    fn start_system_observers(
        &self,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError>;
    /// Verify the bound account against `secrets.db` and pause ONLY this exact
    /// `(destination, binding_epoch)` in `sync_destinations` on sign-out or
    /// mismatch (keeping native calls off DB locks).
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

    fn bound_library_id(&self) -> &LibraryId {
        self.library_id()
    }

    fn is_native_production_backend(&self) -> bool {
        IcloudProvider::is_native_production_backend(self)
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

    fn set_force_download_retry(&self, force: bool) {
        IcloudProvider::set_force_download_retry(self, force);
    }

    fn account_checker(
        &self,
    ) -> Arc<dyn Fn() -> Result<AccountVerification, IcloudError> + Send + Sync> {
        let backend = Arc::clone(self.backend());
        let bound = Arc::clone(self.bound_token());
        Arc::new(move || match backend.current_account_token()? {
            Some(live) if live.token_equals(bound.as_ref()) => Ok(AccountVerification::Matched),
            Some(_) => Ok(AccountVerification::MismatchedAccount),
            None => Ok(AccountVerification::SignedOut),
        })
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
        verify_or_pause_exact_binding(db, secrets, self.backend().as_ref(), token)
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

    fn has_unconfirmed_objects(&self, library_prefix: &str) -> bool {
        self.0.has_unconfirmed_objects(library_prefix)
    }

    fn unresolved_discovery_reason(&self, library_prefix: &str) -> Option<String> {
        self.0.unresolved_discovery_reason(library_prefix)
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

/// Strictly redacted IPC signal emitted by `SyncWorker` on
/// `sync:status-changed` (never leaks library IDs, sibling IDs, paths, or
/// tokens over IPC).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RedactedWorkerStatusSignal {
    state: WorkerState,
    verified_complete: bool,
    last_verified_sync_at: Option<i64>,
    has_siblings: bool,
    has_unresolved_placeholders: bool,
    has_error: bool,
}

impl From<&SyncWorkerStatus> for RedactedWorkerStatusSignal {
    fn from(s: &SyncWorkerStatus) -> Self {
        Self {
            state: s.state,
            verified_complete: s.verified_complete,
            last_verified_sync_at: s.last_verified_sync_at,
            has_siblings: !s.sibling_library_ids.is_empty(),
            has_unresolved_placeholders: s.has_unresolved_placeholders,
            has_error: s.last_error_code.is_some(),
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
            // Coalesced local edits and non-retry flushes (`ManualFlush`) must
            // NOT bypass download backoff via `ReconcileTrigger::Manual`.
            Self::Periodic | Self::ManualFlush | Self::AccountCheck => ReconcileTrigger::Periodic,
            Self::ManualRetry => ReconcileTrigger::Manual,
            Self::Repair => ReconcileTrigger::Repair,
        }
    }
}

type ExitSignal = Arc<(Mutex<bool>, Condvar)>;
type AccountCheckerFn = Arc<dyn Fn() -> Result<AccountVerification, IcloudError> + Send + Sync>;
type DisconnectDbResultSlot = Arc<(Mutex<Option<Result<(), IcloudError>>>, Condvar)>;

struct ActiveRuntime {
    session_gen: u64,
    token: BindingToken,
    provider: Arc<Mutex<Box<dyn SyncWorkerProvider>>>,
    cancel_flag: Arc<AtomicBool>,
    session_aborted: Arc<AtomicBool>,
    account_checker: AccountCheckerFn,
    observers: Option<Box<dyn IcloudObserverHandle>>,
    stop_flag: Arc<AtomicBool>,
    attach_exited: ExitSignal,
    worker_exited: ExitSignal,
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

enum RuntimeSlot {
    Idle,
    Attaching {
        session_gen: u64,
        token: BindingToken,
        cancelled: Arc<AtomicBool>,
        attach_exited: ExitSignal,
    },
    Active(ActiveRuntime),
    Stopping {
        session_gen: u64,
    },
}

type VerifiedPassHook = Arc<dyn Fn(&DestinationKey, &AtomicBool) + Send + Sync>;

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
    pending_disconnect_token: Mutex<Option<BindingToken>>,
    lingering_exits: Mutex<Vec<ExitSignal>>,
    on_verified_pass: Mutex<Option<VerifiedPassHook>>,
    runtime: Mutex<RuntimeSlot>,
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
            pending_disconnect_token: Mutex::new(None),
            lingering_exits: Mutex::new(Vec::new()),
            on_verified_pass: Mutex::new(None),
            runtime: Mutex::new(RuntimeSlot::Idle),
        })
    }

    /// Register an optional lightweight callback invoked after a verified
    /// reconciliation pass completes (before emitting status changed).
    pub fn set_on_verified_pass(&self, hook: Option<VerifiedPassHook>) {
        *self
            .on_verified_pass
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    pub fn has_lingering_runtime(&self) -> bool {
        let mut lingering = self
            .lingering_exits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lingering.retain(|sig| {
            let done = sig.0.lock().unwrap_or_else(|e| e.into_inner());
            !*done
        });
        !lingering.is_empty()
    }

    /// Wait boundedly for any previously timed-out lingering runtime threads to
    /// exit. Returns `ShutdownOutcome::NotRunning` when none exist,
    /// `ShutdownOutcome::Clean` once all have exited, or
    /// `ShutdownOutcome::TimedOut` if any lingering thread is still running.
    pub fn wait_lingering_runtimes(&self, timeout: Duration) -> ShutdownOutcome {
        let deadline = Instant::now() + timeout;
        let signals: Vec<ExitSignal> = {
            let mut lingering = self
                .lingering_exits
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            lingering.retain(|sig| !*sig.0.lock().unwrap_or_else(|e| e.into_inner()));
            lingering.clone()
        };
        if signals.is_empty() {
            return ShutdownOutcome::NotRunning;
        }
        for sig in &signals {
            if !Self::wait_exit_signal_until(sig, deadline) {
                return ShutdownOutcome::TimedOut;
            }
        }
        let _ = self.has_lingering_runtime();
        ShutdownOutcome::Clean
    }

    fn record_lingering(&self, sig: ExitSignal) {
        self.lingering_exits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sig);
    }

    pub fn is_dev(&self) -> bool {
        self.is_dev
    }

    pub fn is_active(&self) -> bool {
        matches!(
            *self.runtime.lock().unwrap_or_else(|e| e.into_inner()),
            RuntimeSlot::Active(_)
        )
    }

    /// Snapshot the active worker `session_gen` when attached to the exact
    /// `(dest, binding_epoch)` and neither paused nor aborted.
    pub fn active_binding_session_gen(
        &self,
        dest: &DestinationKey,
        binding_epoch: u64,
    ) -> Option<u64> {
        let rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let RuntimeSlot::Active(ref rt) = *rt_guard else {
            return None;
        };
        if rt.token.destination != *dest
            || rt.token.binding_epoch != binding_epoch
            || rt.session_aborted.load(Ordering::Acquire)
            || rt.stop_flag.load(Ordering::Acquire)
            || self.session_counter.load(Ordering::Acquire) != rt.session_gen
        {
            return None;
        }
        let sig = self.signals.0.lock().unwrap_or_else(|e| e.into_inner());
        if sig.paused_for_account || sig.stop_requested {
            return None;
        }
        Some(rt.session_gen)
    }

    /// True when the worker is paused for an account sign-out or mismatch.
    pub fn is_paused_for_account(&self) -> bool {
        self.signals
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paused_for_account
    }

    /// Fast check that a snapshotted `session_gen` has not been invalidated by
    /// an account change, pause, disconnect, or shutdown.
    pub fn is_session_gen_still_valid(&self, expected_session_gen: u64) -> bool {
        self.session_counter.load(Ordering::Acquire) == expected_session_gen
            && !self.is_paused_for_account()
    }

    #[cfg(test)]
    pub(crate) fn is_stopping(&self) -> bool {
        matches!(
            *self.runtime.lock().unwrap_or_else(|e| e.into_inner()),
            RuntimeSlot::Stopping { .. }
        )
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
    /// Enforces `PublicationRuntimeMode::Production`, explicit `IcloudConsent`
    /// with `PROVIDER_MANAGED_DISCLOSURE_ID`, exact `(provider, library_id)`
    /// binding match, macOS signing/entitlement/non-dev checks for native
    /// backends, and single-worker exclusivity (refuses attach while any
    /// previous timed-out worker or observer teardown is still alive).
    /// Never exposed to renderer IPC, UI, env vars, or URLs in M4b.
    pub fn attach<P: SyncWorkerProvider>(
        self: &Arc<Self>,
        token: BindingToken,
        runtime_mode: PublicationRuntimeMode,
        consent: &IcloudConsent,
        provider: P,
        config: SyncWorkerConfig,
    ) -> Result<u64, IcloudError> {
        if runtime_mode != PublicationRuntimeMode::Production {
            return Err(IcloudError::ConsentRequired);
        }
        if !consent.has_provider_managed_disclosure() {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        if provider.provider_name() != token.destination.provider
            || provider.bound_library_id() != &token.destination.library_id
        {
            return Err(IcloudError::PathAliasingRejected);
        }

        // Reserve `RuntimeSlot::Attaching` BEFORE native signature verification,
        // SQLite lookup, or live account preflight I/O so concurrent
        // `shutdown()` / `disconnect()` can cancel preflight immediately and
        // implicit replacement of an active worker is refused cleanly.
        let stop_flag = Arc::new(AtomicBool::new(false));
        let session_aborted = Arc::new(AtomicBool::new(false));
        let attach_exited: ExitSignal = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_exited: ExitSignal = Arc::new((Mutex::new(true), Condvar::new()));

        let session_gen = {
            let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if self.has_lingering_runtime() {
                return Err(IcloudError::Io {
                    code: "previous_worker_still_stopping".to_string(),
                });
            }
            match &*rt_guard {
                RuntimeSlot::Idle => {
                    let new_gen = self.session_counter.fetch_add(1, Ordering::AcqRel) + 1;
                    *rt_guard = RuntimeSlot::Attaching {
                        session_gen: new_gen,
                        token: token.clone(),
                        cancelled: Arc::clone(&stop_flag),
                        attach_exited: Arc::clone(&attach_exited),
                    };
                    new_gen
                }
                RuntimeSlot::Attaching { .. } | RuntimeSlot::Stopping { .. } => {
                    return Err(IcloudError::Io {
                        code: "previous_worker_still_stopping".to_string(),
                    });
                }
                RuntimeSlot::Active(_) => {
                    return Err(IcloudError::Io {
                        code: "worker_already_active".to_string(),
                    });
                }
            }
        };

        if provider.is_native_production_backend() {
            if let Err(err) = validate_production_icloud_activation(
                self.is_dev,
                consent,
                &token.destination.library_id,
            ) {
                self.release_attaching_slot(session_gen, &attach_exited);
                return Err(err);
            }
        }

        // Double-check the destination is actively bound in SQLite in
        // `provider_managed` mode (outside `self.runtime`).
        let dest_row = match load_destination(&self.db, &token.destination) {
            Ok(Some(row)) => row,
            Ok(None) => {
                self.release_attaching_slot(session_gen, &attach_exited);
                return Err(IcloudError::DurableState {
                    code: "destination_not_bound".to_string(),
                });
            }
            Err(_) => {
                self.release_attaching_slot(session_gen, &attach_exited);
                return Err(IcloudError::DurableState {
                    code: "load_destination_failed".to_string(),
                });
            }
        };
        if !dest_row.is_active
            || dest_row.status != DestinationStatus::Active
            || dest_row.binding_epoch != token.binding_epoch
            || dest_row.protection_mode != ProtectionMode::ProviderManaged.as_str()
        {
            self.release_attaching_slot(session_gen, &attach_exited);
            return Err(IcloudError::DurableState {
                code: "stale_binding_on_attach".to_string(),
            });
        }

        // Verify live account against `secrets.db` (pausing ONLY this exact
        // binding epoch on mismatch/sign-out) outside `self.runtime`.
        match provider.verify_or_pause_account_in_db(&self.db, &self.secrets, &token) {
            Ok(AccountVerification::Matched) => {}
            Ok(AccountVerification::MismatchedAccount) => {
                self.release_attaching_slot(session_gen, &attach_exited);
                return Err(IcloudError::AccountMismatch);
            }
            Ok(AccountVerification::SignedOut) => {
                self.release_attaching_slot(session_gen, &attach_exited);
                return Err(IcloudError::AccountSignedOut);
            }
            Err(err) => {
                self.release_attaching_slot(session_gen, &attach_exited);
                return Err(err);
            }
        }

        let provider_name = provider.provider_name().to_string();
        let library_id_str = token.destination.library_id.as_str().to_string();
        let account_checker = provider.account_checker();
        let cancel_flag = provider.cancellation_flag();
        let provider_box: Arc<Mutex<Box<dyn SyncWorkerProvider>>> =
            Arc::new(Mutex::new(Box::new(provider)));

        // Promote `Attaching -> Active` atomically under `self.runtime` ONLY
        // if we still own `session_gen` and were not cancelled during preflight!
        {
            let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let still_owns_attaching = matches!(
                *rt_guard,
                RuntimeSlot::Attaching { session_gen: g, .. } if g == session_gen
            );
            if !still_owns_attaching
                || !self.is_session_current(session_gen, &stop_flag)
                || self.has_lingering_runtime()
            {
                if still_owns_attaching {
                    *rt_guard = RuntimeSlot::Idle;
                }
                drop(rt_guard);
                let (l, c) = &*attach_exited;
                *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
                c.notify_all();
                return Err(IcloudError::Cancelled);
            }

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
                let mut last_rep = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
                *last_rep = None;
            }
            {
                let mut pending_disc = self
                    .pending_disconnect_token
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *pending_disc = None;
            }
            {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                *st = SyncWorkerStatus {
                    state: WorkerState::Idle,
                    provider: Some(provider_name),
                    library_id: Some(library_id_str),
                    verified_complete: false,
                    last_verified_sync_at: None,
                    last_trigger: None,
                    sibling_library_ids: Vec::new(),
                    has_unresolved_placeholders: false,
                    completed_passes: 0,
                    last_error_code: None,
                };
            }
            *rt_guard = RuntimeSlot::Active(ActiveRuntime {
                session_gen,
                token: token.clone(),
                provider: Arc::clone(&provider_box),
                cancel_flag,
                session_aborted: Arc::clone(&session_aborted),
                account_checker,
                observers: None,
                stop_flag: Arc::clone(&stop_flag),
                attach_exited: Arc::clone(&attach_exited),
                worker_exited: Arc::clone(&worker_exited),
                thread: None,
            });
        }

        // Register system observers (account change + remote updates) bound to
        // THIS exact `session_gen` with `self.runtime` unlocked!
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

        let observers_res = {
            let prov = provider_box.lock().unwrap_or_else(|e| e.into_inner());
            prov.start_system_observers(on_account_change, on_remote_change)
        };

        let observers = match observers_res {
            Ok(obs) => obs,
            Err(err) => {
                self.cleanup_aborted_attach(session_gen, &attach_exited);
                return Err(err);
            }
        };

        // Check if shutdown, disconnect, or account mismatch invalidated us
        // while `start_system_observers` was running!
        if !self.is_session_current(session_gen, &stop_flag)
            || session_aborted.load(Ordering::Acquire)
        {
            observers.stop();
            self.cleanup_aborted_attach(session_gen, &attach_exited);
            return Err(IcloudError::Cancelled);
        }

        {
            let (ex_lock, _) = &*worker_exited;
            *ex_lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
        }

        let worker_arc = Arc::clone(self);
        let thread_provider = Arc::clone(&provider_box);
        let thread_token = token;
        let thread_config = config;
        let thread_stop = Arc::clone(&stop_flag);
        let thread_aborted = Arc::clone(&session_aborted);
        let thread_exited = Arc::clone(&worker_exited);

        let handle = match std::thread::Builder::new()
            .name("quill-sync-worker".into())
            .spawn(move || {
                worker_arc.run_loop(
                    session_gen,
                    thread_token,
                    runtime_mode,
                    thread_provider,
                    thread_config,
                    thread_stop,
                    thread_aborted,
                );
                let (ex_lock, ex_cvar) = &*thread_exited;
                let mut done = ex_lock.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
                ex_cvar.notify_all();
            }) {
            Ok(h) => h,
            Err(_) => {
                {
                    let (ex_lock, ex_cvar) = &*worker_exited;
                    *ex_lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    ex_cvar.notify_all();
                }
                observers.stop();
                self.cleanup_aborted_attach(session_gen, &attach_exited);
                return Err(IcloudError::Io {
                    code: "sync_worker_spawn_failed".to_string(),
                });
            }
        };

        let rejected_resources = {
            let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if let RuntimeSlot::Active(ref mut rt) = *rt_guard {
                if rt.session_gen == session_gen
                    && self.is_session_current(session_gen, &stop_flag)
                    && !session_aborted.load(Ordering::Acquire)
                {
                    rt.observers = Some(observers);
                    rt.thread = Some(handle);
                    None
                } else {
                    Some((observers, handle))
                }
            } else {
                Some((observers, handle))
            }
        };

        if let Some((obs, worker_handle)) = rejected_resources {
            stop_flag.store(true, Ordering::Release);
            session_aborted.store(true, Ordering::Release);
            {
                let (_, cvar) = &*self.signals;
                cvar.notify_all();
            }
            obs.stop();
            let _ = worker_handle.join();
            self.cleanup_aborted_attach(session_gen, &attach_exited);
            return Err(IcloudError::Cancelled);
        }

        {
            let (l, c) = &*attach_exited;
            *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
            c.notify_all();
        }

        Ok(session_gen)
    }

    fn release_attaching_slot(&self, session_gen: u64, attach_exited: &ExitSignal) {
        {
            let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                *rt_guard,
                RuntimeSlot::Attaching { session_gen: g, .. } if g == session_gen
            ) {
                *rt_guard = RuntimeSlot::Idle;
            }
        }
        let (l, c) = &**attach_exited;
        *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
        c.notify_all();
    }

    fn cleanup_aborted_attach(&self, session_gen: u64, attach_exited: &ExitSignal) {
        // Retain `self.runtime` ownership across status/signal cleanup BEFORE
        // transitioning `Active -> Idle` so a new session can never be clobbered.
        let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*rt_guard, RuntimeSlot::Active(ref r) if r.session_gen == session_gen) {
            {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                if st.state == WorkerState::Idle {
                    st.state = WorkerState::Disabled;
                }
            }
            {
                let (lock, cvar) = &*self.signals;
                let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                if sig.active_session_gen == Some(session_gen) {
                    sig.active_session_gen = None;
                    sig.stop_requested = true;
                    sig.pending_triggers.clear();
                }
                cvar.notify_all();
            }
            *rt_guard = RuntimeSlot::Idle;
        }
        drop(rt_guard);
        let (l, c) = &**attach_exited;
        *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
        c.notify_all();
    }

    fn release_stopping_slot(&self, stopping_gen: u64) {
        let mut rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*rt_guard, RuntimeSlot::Stopping { session_gen } if session_gen == stopping_gen)
        {
            *rt_guard = RuntimeSlot::Idle;
        }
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
    ///
    /// On active sign-out, account mismatch, OR indeterminate identity check
    /// error, invalidates `cancel_flag`, `session_aborted`, `stop_flag`, and
    /// `session_counter` IMMEDIATELY — never blocking the posting thread on a
    /// contended SQLite mutex and never letting an in-flight pass commit.
    pub fn handle_account_notification_for_session(self: &Arc<Self>, session_gen: u64) -> bool {
        let handles = {
            let rt_guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            match &*rt_guard {
                RuntimeSlot::Active(rt) if rt.session_gen == session_gen => Some((
                    rt.token.clone(),
                    Arc::clone(&rt.cancel_flag),
                    Arc::clone(&rt.session_aborted),
                    Arc::clone(&rt.stop_flag),
                    Arc::clone(&rt.account_checker),
                )),
                _ => None,
            }
        };

        let Some((token, cancel_flag, session_aborted, stop_flag, account_checker)) = handles
        else {
            return false;
        };

        {
            let (lock, _) = &*self.signals;
            let sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            if sig.active_session_gen != Some(session_gen) || sig.stop_requested {
                return false;
            }
        }

        // Native observers deliver on a dedicated background `NSOperationQueue`;
        // fail closed explicitly if an unexpected main-thread callback arrives.
        let res = if crate::sync::icloud_probe::is_off_main_thread() {
            account_checker()
        } else {
            Err(IcloudError::MainThreadForbidden)
        };
        self.apply_account_notification_result(
            session_gen,
            &token,
            &cancel_flag,
            &session_aborted,
            &stop_flag,
            res,
        )
    }

    fn persist_account_pause_nonblocking(&self, token: BindingToken, observed: Option<&'static str>) {
        // Persist immediately if `db.conn` is uncontended; if another thread
        // holds the DB lock, offload persistence to a background thread so
        // notification callbacks NEVER block the posting thread on SQLite!
        let can_lock_now = self.db.conn.try_lock().is_ok();
        if can_lock_now {
            let _ = pause_binding_for_account_change(&self.db, &token, observed);
        } else {
            let db = self.db.clone();
            let _ = std::thread::Builder::new()
                .name("quill-sync-acct-pause-db".into())
                .spawn(move || {
                    let _ = pause_binding_for_account_change(&db, &token, observed);
                });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_account_notification_result(
        &self,
        session_gen: u64,
        token: &BindingToken,
        cancel_flag: &AtomicBool,
        session_aborted: &AtomicBool,
        stop_flag: &AtomicBool,
        res: Result<AccountVerification, IcloudError>,
    ) -> bool {
        match res {
            Ok(AccountVerification::SignedOut) => {
                cancel_flag.store(true, Ordering::Release);
                session_aborted.store(true, Ordering::Release);
                stop_flag.store(true, Ordering::Release);
                if self
                    .session_counter
                    .compare_exchange(
                        session_gen,
                        session_gen.saturating_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    self.mark_paused_for_account_session(session_gen);
                    self.persist_account_pause_nonblocking(token.clone(), None);
                }
                true
            }
            Ok(AccountVerification::MismatchedAccount) => {
                cancel_flag.store(true, Ordering::Release);
                session_aborted.store(true, Ordering::Release);
                stop_flag.store(true, Ordering::Release);
                if self
                    .session_counter
                    .compare_exchange(
                        session_gen,
                        session_gen.saturating_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    self.mark_paused_for_account_session(session_gen);
                    self.persist_account_pause_nonblocking(
                        token.clone(),
                        Some("icloud-unmatched-account"),
                    );
                }
                true
            }
            Err(err) => {
                // Fail closed immediately on indeterminate account identity so
                // an in-flight pass can NEVER write, delete, or commit!
                cancel_flag.store(true, Ordering::Release);
                session_aborted.store(true, Ordering::Release);
                stop_flag.store(true, Ordering::Release);
                if self
                    .session_counter
                    .compare_exchange(
                        session_gen,
                        session_gen.saturating_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    self.mark_indeterminate_account_error(session_gen, err.category_code());
                }
                true
            }
            Ok(AccountVerification::Matched) => {
                let (lock, cvar) = &*self.signals;
                let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                if sig.active_session_gen != Some(session_gen) || sig.stop_requested {
                    return false;
                }
                sig.pending_triggers.insert(PendingTrigger::AccountCheck);
                cvar.notify_all();
                true
            }
        }
    }

    fn mark_indeterminate_account_error(&self, session_gen: u64, code: &str) {
        let matched = {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            let is_match = sig.active_session_gen == Some(session_gen);
            if is_match {
                sig.paused_for_account = true;
                sig.pending_triggers.clear();
                sig.local_edit_first_at = None;
                sig.local_edit_last_at = None;
            }
            cvar.notify_all();
            is_match
        };
        if !matched {
            return;
        }
        let snapshot = {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Error;
            st.verified_complete = false;
            st.last_error_code = Some(code.to_string());
            st.clone()
        };
        self.emit_redacted_status(&snapshot);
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
        if let RuntimeSlot::Active(ref rt) = *rt_guard {
            rt.cancel_flag.store(true, Ordering::Release);
            if let Ok(prov) = rt.provider.try_lock() {
                prov.cancel_transfers();
            }
        }
    }

    /// Disconnect the active destination cleanly: invalidates in-memory
    /// session/cancel/abort flags FIRST, persists SQLite disconnection within
    /// `timeout` (propagating errors or timeouts and preserving a retry path
    /// without ever claiming `Disconnected` while SQLite stays active!), and
    /// tears down observers and the worker thread within the same shared
    /// `timeout` deadline. Returns `Ok(ShutdownOutcome::NotRunning)` without
    /// emitting `Disconnected` when no active runtime or pending disconnect
    /// token exists.
    pub fn disconnect(&self, timeout: Duration) -> Result<ShutdownOutcome, IcloudError> {
        let deadline = Instant::now() + timeout;

        // 1. Reserve `RuntimeSlot::Stopping` for active runtime, in-flight
        //    attach, OR a pending disconnect retry BEFORE any SQLite wait or
        //    observer teardown so no concurrent `attach()` can overlap.
        let (mut active_rt, attaching_exited, stopping_gen, token_to_disconnect) = {
            let mut guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeSlot::Active(a) => {
                    let gen = a.session_gen;
                    let active = match std::mem::replace(
                        &mut *guard,
                        RuntimeSlot::Stopping { session_gen: gen },
                    ) {
                        RuntimeSlot::Active(x) => x,
                        _ => unreachable!(),
                    };
                    self.invalidate_active_runtime(&active);
                    let tok = active.token.clone();
                    *self
                        .pending_disconnect_token
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(tok.clone());
                    (Some(active), None, gen, tok)
                }
                RuntimeSlot::Attaching { session_gen, .. } => {
                    let gen = *session_gen;
                    let (tok, cancelled, attach_exited) = match std::mem::replace(
                        &mut *guard,
                        RuntimeSlot::Stopping { session_gen: gen },
                    ) {
                        RuntimeSlot::Attaching {
                            token,
                            cancelled,
                            attach_exited,
                            ..
                        } => (token, cancelled, attach_exited),
                        _ => unreachable!(),
                    };
                    let _ = self.session_counter.compare_exchange(
                        gen,
                        gen.saturating_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    cancelled.store(true, Ordering::Release);
                    *self
                        .pending_disconnect_token
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(tok.clone());
                    (None, Some(attach_exited), gen, tok)
                }
                RuntimeSlot::Stopping { .. } => {
                    return Err(IcloudError::Io {
                        code: "previous_worker_still_stopping".to_string(),
                    });
                }
                RuntimeSlot::Idle => {
                    let pending_tok = self
                        .pending_disconnect_token
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    // No active runtime and no pending disconnect retry ->
                    // still wait boundedly for any lingering thread from an
                    // earlier timed-out stop before claiming NotRunning!
                    let Some(tok) = pending_tok else {
                        drop(guard);
                        return Ok(self.wait_lingering_runtimes(
                            deadline.saturating_duration_since(Instant::now()),
                        ));
                    };
                    let gen = self.session_counter.fetch_add(1, Ordering::AcqRel) + 1;
                    *guard = RuntimeSlot::Stopping { session_gen: gen };
                    (None, None, gen, tok)
                }
            }
        };

        // 2. Persist SQLite disconnection strictly bounded by `deadline`,
        //    while `Stopping` blocks any concurrent reattach.
        let mut persist_err: Option<IcloudError> = None;
        match self.disconnect_destination_bounded(&token_to_disconnect, deadline) {
            Ok(()) => {
                *self
                    .pending_disconnect_token
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
            }
            Err(err) => {
                persist_err = Some(err);
            }
        }

        // 3. Finish observer/attach/worker teardown within the same `deadline`.
        let outcome = if let Some(ref mut active) = active_rt {
            self.finish_teardown_until(active, deadline)
        } else if let Some(attach_exited) = attaching_exited {
            if Self::wait_exit_signal_until(&attach_exited, deadline) {
                ShutdownOutcome::Clean
            } else {
                self.record_lingering(attach_exited);
                ShutdownOutcome::TimedOut
            }
        } else {
            ShutdownOutcome::NotRunning
        };

        // 4. Publish final status WHILE STILL HOLDING `RuntimeSlot::Stopping`
        //    (with no mutex held during event emission), then release to `Idle`.
        if let Some(err) = persist_err {
            {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.state = WorkerState::Error;
                st.verified_complete = false;
                st.last_error_code = Some(err.category_code().to_string());
            }
            self.emit_status_snapshot();
            self.release_stopping_slot(stopping_gen);
            return Err(err);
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
        self.release_stopping_slot(stopping_gen);
        Ok(outcome)
    }

    fn disconnect_destination_bounded(
        &self,
        token: &BindingToken,
        deadline: Instant,
    ) -> Result<(), IcloudError> {
        let db_clone = self.db.clone();
        let token_clone = token.clone();
        let result_slot: DisconnectDbResultSlot = Arc::new((Mutex::new(None), Condvar::new()));
        let exited_sig: ExitSignal = Arc::new((Mutex::new(false), Condvar::new()));
        let res_for_thread = Arc::clone(&result_slot);
        let exited_for_thread = Arc::clone(&exited_sig);

        let join_res = std::thread::Builder::new()
            .name("quill-sync-disconnect-db".into())
            .spawn(move || {
                let outcome = match disconnect_destination(&db_clone, &token_clone) {
                    Ok(()) => Ok(()),
                    Err(DurablePublishError::StaleBinding { .. }) => {
                        // Also allow disconnecting this exact destination when
                        // the worker already paused it (`PausedAccountMismatch`
                        // or `PausedUnsupported`) with no active supersession,
                        // or when SQLite durably confirms it is already
                        // `Disconnected` (never swallowing lookup errors or
                        // supersession by a newer active epoch!).
                        match disconnect_paused_destination(&db_clone, &token_clone) {
                            Ok(()) => Ok(()),
                            Err(DurablePublishError::StaleBinding { .. }) => {
                                match load_destination(&db_clone, &token_clone.destination) {
                                    Ok(Some(row))
                                        if !row.is_active
                                            && row.status == DestinationStatus::Disconnected =>
                                    {
                                        Ok(())
                                    }
                                    Ok(Some(_)) => Err(IcloudError::DurableState {
                                        code: "disconnect_superseded_or_still_active".to_string(),
                                    }),
                                    Ok(None) => Err(IcloudError::DurableState {
                                        code: "destination_not_found".to_string(),
                                    }),
                                    Err(lookup_err) => Err(IcloudError::DurableState {
                                        code: super::icloud::sanitize_detail(
                                            &lookup_err.to_string(),
                                        ),
                                    }),
                                }
                            }
                            Err(other) => Err(IcloudError::DurableState {
                                code: super::icloud::sanitize_detail(&other.to_string()),
                            }),
                        }
                    }
                    Err(other) => Err(IcloudError::DurableState {
                        code: super::icloud::sanitize_detail(&other.to_string()),
                    }),
                };
                {
                    let (l, c) = &*res_for_thread;
                    *l.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                    c.notify_all();
                }
                {
                    let (l, c) = &*exited_for_thread;
                    *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    c.notify_all();
                }
            });

        let handle = match join_res {
            Ok(h) => h,
            Err(_) => {
                return Err(IcloudError::Io {
                    code: "disconnect_db_spawn_failed".to_string(),
                });
            }
        };

        let (l, c) = &*result_slot;
        let mut guard = l.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            let now = Instant::now();
            if now >= deadline {
                drop(guard);
                self.record_lingering(exited_sig);
                return Err(IcloudError::Io {
                    code: "disconnect_timed_out".to_string(),
                });
            }
            let wait = deadline.saturating_duration_since(now);
            let (next, wait_res) = c
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
            if wait_res.timed_out() && guard.is_none() {
                drop(guard);
                self.record_lingering(exited_sig);
                return Err(IcloudError::Io {
                    code: "disconnect_timed_out".to_string(),
                });
            }
        }
        let outcome = guard.take().expect("result populated");
        drop(guard);
        let _ = handle.join();
        outcome
    }

    /// Bounded shutdown invoked from `Core::shutdown()` AFTER
    /// `Core::flush_pending_writes()` has committed the final local reading
    /// position durably in SQLite. Never hangs app quit on slow cloud I/O,
    /// blocked observer startup, or slow observer teardown, and reserves
    /// `RuntimeSlot::Stopping` throughout teardown so no concurrent `attach`
    /// can overlap or have its status overwritten.
    pub fn shutdown(&self, timeout: Duration) -> ShutdownOutcome {
        let deadline = Instant::now() + timeout;
        enum ShutdownTarget {
            Active(ActiveRuntime),
            Attaching(ExitSignal),
        }
        let (target, stopping_gen) = {
            let mut guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeSlot::Active(a) => {
                    let gen = a.session_gen;
                    let rt = match std::mem::replace(
                        &mut *guard,
                        RuntimeSlot::Stopping { session_gen: gen },
                    ) {
                        RuntimeSlot::Active(x) => x,
                        _ => unreachable!(),
                    };
                    self.invalidate_active_runtime(&rt);
                    (ShutdownTarget::Active(rt), gen)
                }
                RuntimeSlot::Attaching { session_gen, .. } => {
                    let gen = *session_gen;
                    let (cancelled, attach_exited) = match std::mem::replace(
                        &mut *guard,
                        RuntimeSlot::Stopping { session_gen: gen },
                    ) {
                        RuntimeSlot::Attaching {
                            cancelled,
                            attach_exited,
                            ..
                        } => (cancelled, attach_exited),
                        _ => unreachable!(),
                    };
                    let _ = self.session_counter.compare_exchange(
                        gen,
                        gen.saturating_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    cancelled.store(true, Ordering::Release);
                    (ShutdownTarget::Attaching(attach_exited), gen)
                }
                RuntimeSlot::Stopping { .. } => return ShutdownOutcome::TimedOut,
                RuntimeSlot::Idle => {
                    drop(guard);
                    return self.wait_lingering_runtimes(
                        deadline.saturating_duration_since(Instant::now()),
                    );
                }
            }
        };

        let outcome = match target {
            ShutdownTarget::Active(mut active) => self.finish_teardown_until(&mut active, deadline),
            ShutdownTarget::Attaching(attach_exited) => {
                if Self::wait_exit_signal_until(&attach_exited, deadline) {
                    ShutdownOutcome::Clean
                } else {
                    self.record_lingering(attach_exited);
                    ShutdownOutcome::TimedOut
                }
            }
        };

        // Update status to `Disabled` WHILE still holding `RuntimeSlot::Stopping`
        // so no newer session can have its status clobbered after release.
        {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Disabled;
        }
        self.release_stopping_slot(stopping_gen);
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

    fn invalidate_active_runtime(&self, active: &ActiveRuntime) {
        let _ = self.session_counter.compare_exchange(
            active.session_gen,
            active.session_gen.saturating_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        active.stop_flag.store(true, Ordering::Release);
        active.session_aborted.store(true, Ordering::Release);
        active.cancel_flag.store(true, Ordering::Release);

        {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            if sig.active_session_gen == Some(active.session_gen) {
                sig.active_session_gen = None;
                sig.stop_requested = true;
                sig.pending_triggers.clear();
                sig.local_edit_first_at = None;
                sig.local_edit_last_at = None;
            }
            cvar.notify_all();
        }

        if let Ok(prov) = active.provider.try_lock() {
            prov.cancel_transfers();
        }
    }

    fn wait_exit_signal_until(sig: &ExitSignal, deadline: Instant) -> bool {
        let (ex_lock, ex_cvar) = &**sig;
        let mut exited = ex_lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*exited {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, res) = ex_cvar
                .wait_timeout(exited, wait)
                .unwrap_or_else(|e| e.into_inner());
            exited = guard;
            if res.timed_out() && !*exited {
                return false;
            }
        }
        true
    }

    fn finish_teardown_until(
        &self,
        active: &mut ActiveRuntime,
        deadline: Instant,
    ) -> ShutdownOutcome {
        let mut timed_out = false;

        // 1. If an attach is still mid-observer-startup, wait strictly up to
        //    `deadline` for it to observe cancellation and tear down.
        if !Self::wait_exit_signal_until(&active.attach_exited, deadline) {
            timed_out = true;
            self.record_lingering(Arc::clone(&active.attach_exited));
        }

        // 2. Tear down native run-loop observers strictly within `deadline`.
        if let Some(obs) = active.observers.take() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let obs_exited_sig = obs.exited_signal();
            let stop_done = Arc::new((Mutex::new(Option::<bool>::None), Condvar::new()));
            let stop_done_thread = Arc::clone(&stop_done);
            let stop_sig = Arc::new((Mutex::new(false), Condvar::new()));
            let stop_sig_thread = Arc::clone(&stop_sig);

            let join_res = std::thread::Builder::new()
                .name("quill-sync-observer-stop".into())
                .spawn(move || {
                    let clean = obs.stop_bounded(remaining);
                    drop(obs);
                    {
                        let (l, c) = &*stop_done_thread;
                        let mut g = l.lock().unwrap_or_else(|e| e.into_inner());
                        *g = Some(clean);
                        c.notify_all();
                    }
                    {
                        let (l, c) = &*stop_sig_thread;
                        let mut g = l.lock().unwrap_or_else(|e| e.into_inner());
                        *g = true;
                        c.notify_all();
                    }
                });

            match join_res {
                Ok(obs_join) => {
                    let (l, c) = &*stop_done;
                    let mut g = l.lock().unwrap_or_else(|e| e.into_inner());
                    while g.is_none() {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let wait = deadline.saturating_duration_since(now);
                        let (guard, res) = c
                            .wait_timeout(g, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        g = guard;
                        if res.timed_out() && g.is_none() {
                            break;
                        }
                    }
                    match *g {
                        Some(true) => {
                            drop(g);
                            let _ = obs_join.join();
                        }
                        Some(false) => {
                            drop(g);
                            let _ = obs_join.join();
                            timed_out = true;
                            if let Some(sig) = obs_exited_sig {
                                self.record_lingering(sig);
                            }
                        }
                        None => {
                            drop(g);
                            timed_out = true;
                            self.record_lingering(stop_sig);
                            if let Some(sig) = obs_exited_sig {
                                self.record_lingering(sig);
                            }
                        }
                    }
                }
                Err(_) => {
                    timed_out = true;
                }
            }
        }

        // 3. Wait up to the SAME `deadline` for the worker thread to finish.
        if Self::wait_exit_signal_until(&active.worker_exited, deadline) {
            if let Some(handle) = active.thread.take() {
                let _ = handle.join();
            }
        } else {
            timed_out = true;
            self.record_lingering(Arc::clone(&active.worker_exited));
        }

        if timed_out {
            ShutdownOutcome::TimedOut
        } else {
            ShutdownOutcome::Clean
        }
    }

    fn is_session_current(&self, session_gen: u64, stop_flag: &AtomicBool) -> bool {
        !stop_flag.load(Ordering::Acquire)
            && self.session_counter.load(Ordering::Acquire) == session_gen
    }

    #[allow(clippy::too_many_arguments)]
    fn run_loop(
        &self,
        session_gen: u64,
        token: BindingToken,
        runtime_mode: PublicationRuntimeMode,
        provider: Arc<Mutex<Box<dyn SyncWorkerProvider>>>,
        config: SyncWorkerConfig,
        stop_flag: Arc<AtomicBool>,
        session_aborted: Arc<AtomicBool>,
    ) {
        let mut next_periodic = Instant::now() + config.periodic_interval;
        let mut next_placeholder_recheck: Option<Instant> = None;

        loop {
            // Wait for the next trigger, coalesced local-edit deadline,
            // bounded placeholder re-check, periodic sweep, or shutdown signal.
            let next_job: Option<(PendingTrigger, u64, bool)> = {
                let (lock, cvar) = &*self.signals;
                let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if stop_flag.load(Ordering::Acquire)
                        || session_aborted.load(Ordering::Acquire)
                        || sig.stop_requested
                        || sig.active_session_gen != Some(session_gen)
                    {
                        break None;
                    }

                    // Priority 1: Account identity checks ALWAYS run even if
                    // paused, and NEVER advance `completed_flush_epoch` so a
                    // concurrent `flush_now` waits for a real reconciliation pass!
                    if sig.pending_triggers.remove(&PendingTrigger::AccountCheck) {
                        break Some((PendingTrigger::AccountCheck, 0, false));
                    }

                    if sig.paused_for_account || sig.paused_for_unsupported {
                        next_placeholder_recheck = None;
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

                    // Priority 3b: Bounded placeholder re-check timer so an
                    // acknowledged provider download finishes without a file
                    // event or second Retry click, without busy-looping.
                    if let Some(due) = next_placeholder_recheck {
                        if now >= due {
                            next_placeholder_recheck = None;
                            let epoch = sig.flush_request_epoch;
                            break Some((PendingTrigger::Periodic, epoch, false));
                        }
                    }

                    // Priority 4: Periodic timer.
                    if now >= next_periodic {
                        let epoch = sig.flush_request_epoch;
                        break Some((PendingTrigger::Periodic, epoch, false));
                    }

                    // Sleep until earliest deadline or signal wakeup.
                    let mut wake_at = next_periodic;
                    if let Some(d) = local_deadline {
                        wake_at = wake_at.min(d);
                    }
                    if let Some(d) = next_placeholder_recheck {
                        wake_at = wake_at.min(d);
                    }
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

            let (should_continue, placeholder_recheck_after) = self.execute_single_pass(
                session_gen,
                &token,
                runtime_mode,
                &provider,
                trigger,
                force_retry,
                &stop_flag,
                &session_aborted,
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

            if trigger != PendingTrigger::AccountCheck {
                next_periodic = Instant::now() + config.periodic_interval;
                next_placeholder_recheck =
                    placeholder_recheck_after.map(|delay| Instant::now() + delay);
            }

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
        session_aborted: &Arc<AtomicBool>,
    ) -> (bool, Option<Duration>) {
        if !self.is_session_current(session_gen, stop_flag)
            || session_aborted.load(Ordering::Acquire)
        {
            return (false, None);
        }

        // Step 1: Verify live account token via native object equality BEFORE
        // running reconciliation or publishing.
        let mut prov = provider_mutex.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_session_current(session_gen, stop_flag)
            || session_aborted.load(Ordering::Acquire)
        {
            return (false, None);
        }
        if force_retry {
            prov.reset_cancellation();
        }

        match prov.verify_or_pause_account_in_db(&self.db, &self.secrets, token) {
            Ok(AccountVerification::Matched) => {
                if trigger == PendingTrigger::AccountCheck {
                    return (true, None);
                }
            }
            Ok(AccountVerification::SignedOut | AccountVerification::MismatchedAccount) => {
                session_aborted.store(true, Ordering::Release);
                prov.cancel_transfers();
                self.pause_worker_for_account_mismatch(session_gen);
                return (false, None);
            }
            Err(IcloudError::AccountSignedOut | IcloudError::AccountMismatch) => {
                let _ = pause_binding_for_account_change(&self.db, token, None);
                session_aborted.store(true, Ordering::Release);
                prov.cancel_transfers();
                self.pause_worker_for_account_mismatch(session_gen);
                return (false, None);
            }
            Err(err) => {
                self.update_error_status(session_gen, stop_flag, err.category_code());
                return (true, None);
            }
        }

        // Mark `Syncing`. Clear stale error codes on explicit retry so readers
        // polling during an active retry pass do not see a pre-retry error.
        if self.is_session_current(session_gen, stop_flag) {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::Syncing;
            if force_retry {
                st.last_error_code = None;
            }
            st.last_trigger = Some(trigger.to_reconcile_trigger().as_str().to_string());
        }

        let options = ReconcileOptions {
            observed_account_id: Some(token.destination.account_id.clone()),
            now_ms: None,
            force_retry_failed: force_retry,
            retry_cancelled: false,
            verify_local_integrity: true,
            abort_flag: Some(Arc::clone(session_aborted)),
        };

        // Honor manual retry (`force_retry`) inside `IcloudProvider`'s
        // `DownloadRequestScheduler` too so backed-off placeholders retry now.
        prov.set_force_download_retry(force_retry);
        let mut prov_ref = DynWorkerProviderRef(&mut **prov);
        let rec_res = reconcile(
            &self.db,
            token,
            runtime_mode,
            &mut prov_ref,
            trigger.to_reconcile_trigger(),
            &options,
        );
        prov.set_force_download_retry(false);

        // Re-check session validity AND live account BEFORE dispatching any
        // host event or claiming completion!
        if !self.is_session_current(session_gen, stop_flag)
            || session_aborted.load(Ordering::Acquire)
        {
            return (false, None);
        }
        if prov.verify_account_live().is_err() {
            let _ = prov.verify_or_pause_account_in_db(&self.db, &self.secrets, token);
            session_aborted.store(true, Ordering::Release);
            prov.cancel_transfers();
            self.pause_worker_for_account_mismatch(session_gen);
            return (false, None);
        }

        match rec_res {
            Ok(report) => {
                let needs_retry =
                    matches!(report.publish, PublishCycleOutcome::NeedsRetry { .. });
                let download_failed = report.downloads.failed > 0;
                let incomplete_discovery = report.unresolved_discovery_reason.is_some();
                let waiting_placeholders = report.downloads.pending_placeholders > 0;
                let placeholder_recheck_after = if report.sibling_libraries.is_empty() {
                    report
                        .downloads
                        .earliest_placeholder_recheck_at
                        .map(|next_at_ms| {
                            let now_ms = chrono::Utc::now().timestamp_millis();
                            let wait_ms = next_at_ms.saturating_sub(now_ms).clamp(100, 30_000);
                            Duration::from_millis(wait_ms as u64)
                        })
                } else {
                    None
                };

                let (next_state, error_code): (WorkerState, Option<String>) =
                    if !report.sibling_libraries.is_empty() {
                        (
                            WorkerState::AmbiguousSiblings,
                            Some("ambiguous_sibling_libraries".to_string()),
                        )
                    } else if needs_retry || download_failed {
                        let code = self.detect_redacted_retry_error_code(token);
                        (WorkerState::Error, Some(code.to_string()))
                    } else if incomplete_discovery {
                        (WorkerState::Error, Some("incomplete_discovery".to_string()))
                    } else if matches!(
                        report.publish,
                        PublishCycleOutcome::StagedPendingConfirmation { .. }
                    ) || report.has_unresolved_placeholders
                        || waiting_placeholders
                    {
                        (
                            WorkerState::PendingConfirmation,
                            if report.has_unresolved_placeholders || waiting_placeholders {
                                Some("placeholder_pending".to_string())
                            } else {
                                None
                            },
                        )
                    } else if report.verified_complete {
                        (WorkerState::Idle, None)
                    } else {
                        (WorkerState::PendingConfirmation, None)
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

                let should_emit = self.is_session_current(session_gen, stop_flag)
                    && !session_aborted.load(Ordering::Acquire)
                    && self.is_binding_still_active(token);
                if !should_emit {
                    return (false, None);
                }

                {
                    let mut last_rep = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
                    *last_rep = Some(report);
                }

                if !affected.is_empty() {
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
                    st.last_error_code = error_code;
                    st.clone()
                };

                // Re-verify active binding & session generation right before
                // host dispatch so invalidated callbacks NEVER dispatch!
                if self.is_session_current(session_gen, stop_flag)
                    && !session_aborted.load(Ordering::Acquire)
                    && self.is_binding_still_active(token)
                {
                    if verified_complete {
                        let hook = self
                            .on_verified_pass
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if let Some(hook) = hook {
                            hook(&token.destination, stop_flag);
                        }
                    }
                    self.emit_redacted_status(&snapshot);
                }
                (true, placeholder_recheck_after)
            }
            Err(ReconcileError::RemoteFormatUnsupported { .. }) => {
                {
                    let (lock, cvar) = &*self.signals;
                    let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if sig.active_session_gen == Some(session_gen) {
                        sig.paused_for_unsupported = true;
                    }
                    cvar.notify_all();
                }
                if self.is_session_current(session_gen, stop_flag) {
                    let snapshot = {
                        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                        st.state = WorkerState::PausedUnsupported;
                        st.verified_complete = false;
                        st.completed_passes = st.completed_passes.saturating_add(1);
                        st.last_error_code = Some("remote_format_unsupported".to_string());
                        st.clone()
                    };
                    self.emit_redacted_status(&snapshot);
                }
                (false, None)
            }
            Err(ReconcileError::Publish(DurablePublishError::AccountMismatch { .. })) => {
                let _ = prov.verify_or_pause_account_in_db(&self.db, &self.secrets, token);
                session_aborted.store(true, Ordering::Release);
                prov.cancel_transfers();
                self.pause_worker_for_account_mismatch(session_gen);
                (false, None)
            }
            Err(ReconcileError::Publish(DurablePublishError::StaleBinding { .. }))
            | Err(ReconcileError::Publish(DurablePublishError::StaleCallback { .. }))
            | Err(ReconcileError::StaleCallback { .. }) => {
                // Binding invalidated concurrently; exit cleanly without emitting.
                (false, None)
            }
            Err(other) => {
                let code = classify_error_text(&other.to_string(), &other);
                self.update_error_status(session_gen, stop_flag, code);
                (true, None)
            }
        }
    }

    fn detect_redacted_retry_error_code(&self, token: &BindingToken) -> &'static str {
        let conn = self.db.reader();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT last_error FROM sync_staged_objects
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND last_error IS NOT NULL AND last_error != ''
             ORDER BY updated_at DESC LIMIT 1",
        ) {
            if let Ok(raw) = stmt.query_row(
                rusqlite::params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                ],
                |r| r.get::<_, String>(0),
            ) {
                if let Some(code) = classify_raw_error_str(&raw) {
                    return code;
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT last_error FROM sync_download_queue
             WHERE provider = ?1 AND account_id = ?2 AND library_id = ?3
               AND status = 'failed'
               AND last_error IS NOT NULL AND last_error != ''
             ORDER BY updated_at DESC LIMIT 1",
        ) {
            if let Ok(raw) = stmt.query_row(
                rusqlite::params![
                    token.destination.provider,
                    token.destination.account_id,
                    token.destination.library_id.as_str(),
                ],
                |r| r.get::<_, String>(0),
            ) {
                if let Some(code) = classify_raw_error_str(&raw) {
                    return code;
                }
            }
        }
        "retry_required"
    }

    fn pause_worker_for_account_mismatch(&self, session_gen: u64) {
        if self
            .session_counter
            .compare_exchange(
                session_gen,
                session_gen.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            self.mark_paused_for_account_session(session_gen);
        }
    }

    fn mark_paused_for_account_session(&self, session_gen: u64) {
        let matched = {
            let (lock, cvar) = &*self.signals;
            let mut sig = lock.lock().unwrap_or_else(|e| e.into_inner());
            let is_match = sig.active_session_gen == Some(session_gen);
            if is_match {
                sig.paused_for_account = true;
                sig.pending_triggers.clear();
                sig.local_edit_first_at = None;
                sig.local_edit_last_at = None;
            }
            cvar.notify_all();
            is_match
        };
        if !matched {
            return;
        }
        let snapshot = {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = WorkerState::PausedAccountMismatch;
            st.verified_complete = false;
            st.last_error_code = Some("account_mismatch".to_string());
            st.clone()
        };
        self.emit_redacted_status(&snapshot);
    }

    fn update_error_status(&self, session_gen: u64, stop_flag: &AtomicBool, code: &str) {
        if !self.is_session_current(session_gen, stop_flag) {
            return;
        }
        let snapshot = {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.state = if code == "ambiguous_sibling_libraries" {
                WorkerState::AmbiguousSiblings
            } else {
                WorkerState::Error
            };
            st.verified_complete = false;
            st.completed_passes = st.completed_passes.saturating_add(1);
            st.last_error_code = Some(code.to_string());
            st.clone()
        };
        if self.is_session_current(session_gen, stop_flag) {
            self.emit_redacted_status(&snapshot);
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

    fn emit_redacted_status(&self, snapshot: &SyncWorkerStatus) {
        let signal = RedactedWorkerStatusSignal::from(snapshot);
        self.host.emit_json(SYNC_STATUS_CHANGED_EVENT, &signal);
    }

    fn emit_status_snapshot(&self) {
        let snapshot = self.status();
        self.emit_redacted_status(&snapshot);
    }
}

fn classify_raw_error_str(raw: &str) -> Option<&'static str> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("ambiguous_sibling_libraries") {
        Some("ambiguous_sibling_libraries")
    } else if lower.contains("remote_library_missing") {
        Some("remote_library_missing")
    } else if lower.contains("incomplete_discovery") {
        Some("incomplete_discovery")
    } else if lower.contains("quota_exceeded") {
        Some("quota_exceeded")
    } else if lower.contains("offline") {
        Some("offline")
    } else if lower.contains("low_disk_space") {
        Some("low_disk_space")
    } else if lower.contains("placeholder_pending") {
        Some("placeholder_pending")
    } else if lower.contains("coordinator_failed") {
        Some("coordinator_failed")
    } else if lower.contains("account_mismatch") || lower.contains("account_signed_out") {
        Some("account_mismatch")
    } else if lower.contains("cancelled") {
        Some("cancelled")
    } else if lower.contains("unresolved_conflict") {
        Some("unresolved_conflict")
    } else if lower.contains("permission_denied") {
        Some("permission_denied")
    } else {
        None
    }
}

fn classify_error_text(raw: &str, err: &ReconcileError) -> &'static str {
    if let Some(code) = classify_raw_error_str(raw) {
        return code;
    }
    if matches!(err, ReconcileError::Format(_)) {
        "format_error"
    } else if matches!(err, ReconcileError::Provider(_)) {
        "provider_transient"
    } else {
        "reconcile_error"
    }
}

/// Helper verifying that `consent` satisfies M4b's activation boundary for
/// macOS production iCloud attachment (`!is_dev`, macOS, explicit disclosure,
/// expected bundle, and valid macOS code signature with the iCloud container
/// entitlement).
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
        Err(IcloudError::UnsupportedPlatform)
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
        if !crate::sync::icloud::native_macos::is_signed_and_entitled_mac_app() {
            return Err(IcloudError::RefusedUnbundled);
        }
        Ok(())
    }
}
