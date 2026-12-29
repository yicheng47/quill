use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{JoinHandle, ThreadId};

use serde::Serialize;

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::sync::controller::{LibrarySyncController, LocalResetPrepReport};
use crate::sync::device::DeviceIdentity;
use crate::sync::worker::{SyncWorker, DEFAULT_SHUTDOWN_TIMEOUT};
use crate::{logging, mcp, panic_hook, paths, pdfium, secrets::Secrets};

enum WriteJob {
    Run(Box<dyn FnOnce() + Send + 'static>),
    Flush(mpsc::SyncSender<()>),
}

/// Single-threaded FIFO queue for fast SQLite library writes so concurrent
/// fire-and-forget dispatches (such as rapid page turns) commit in exact
/// submission order and drain cleanly on close/quit.
pub(crate) struct OrderedWriteQueue {
    tx: Mutex<Option<mpsc::Sender<WriteJob>>>,
    in_flight: Arc<AtomicUsize>,
    worker_tid: ThreadId,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl OrderedWriteQueue {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel::<WriteJob>();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let worker_in_flight = Arc::clone(&in_flight);
        let handle = std::thread::Builder::new()
            .name("quill-write-queue".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        WriteJob::Run(task) => {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                            worker_in_flight.fetch_sub(1, Ordering::Release);
                        }
                        WriteJob::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("spawn quill-write-queue thread");
        let worker_tid = handle.thread().id();
        Self {
            tx: Mutex::new(Some(tx)),
            in_flight,
            worker_tid,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub(crate) fn submit<T, F>(
        &self,
        core: Arc<Core>,
        f: F,
    ) -> tokio::sync::oneshot::Receiver<AppResult<T>>
    where
        T: Send + 'static,
        F: FnOnce(&Core) -> AppResult<T> + Send + 'static,
    {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let guard = match self.tx.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(sender) = guard.as_ref() {
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            let job = WriteJob::Run(Box::new(move || {
                let result = f(&core);
                let _ = done_tx.send(result);
            }));
            if sender.send(job).is_err() {
                self.in_flight.fetch_sub(1, Ordering::Release);
            }
        } else {
            let _ = done_tx.send(Err(AppError::Other("Write queue shut down".into())));
        }
        done_rx
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.in_flight.load(Ordering::Acquire) > 0
    }

    pub(crate) fn flush(&self) {
        if std::thread::current().id() == self.worker_tid {
            return;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let sent = {
            let guard = match self.tx.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard
                .as_ref()
                .is_some_and(|sender| sender.send(WriteJob::Flush(ack_tx)).is_ok())
        };
        if sent {
            let _ = ack_rx.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn enqueue_test_hook(&self, hook: Box<dyn FnOnce() + Send + 'static>) {
        let guard = match self.tx.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(sender) = guard.as_ref() {
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            if sender.send(WriteJob::Run(hook)).is_err() {
                self.in_flight.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

impl Drop for OrderedWriteQueue {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tx.lock() {
            guard.take();
        }
        if std::thread::current().id() != self.worker_tid {
            if let Ok(mut handle_guard) = self.handle.lock() {
                if let Some(handle) = handle_guard.take() {
                    let _ = handle.join();
                }
            }
        }
    }
}

/// Host-shell capabilities required by `quill-core`.
pub trait ShellHost: Send + Sync + 'static {
    fn emit(&self, event: &str, payload: serde_json::Value);
    fn emit_to(&self, window: &str, event: &str, payload: serde_json::Value);
    fn open_url(&self, url: &str) -> AppResult<()>;
    fn reveal_path(&self, path: &Path) -> AppResult<()>;
}

impl dyn ShellHost {
    pub fn emit_json<T: Serialize>(&self, event: &str, payload: &T) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.emit(event, value);
        }
    }

    pub fn emit_to_json<T: Serialize>(&self, window: &str, event: &str, payload: &T) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.emit_to(window, event, value);
        }
    }
}

#[derive(Debug, Clone)]
pub struct BootConfig {
    pub app_data_base_dir: PathBuf,
    pub log_dir: PathBuf,
    pub is_dev: bool,
    pub mcp_binary_path: PathBuf,
    pub pdfium_path: Option<PathBuf>,
    pub dict_path: Option<PathBuf>,
    pub expected_identity: Option<paths::ExpectedBuildIdentity>,
}

pub struct Core {
    pub local_dir: PathBuf,
    pub log_dir: PathBuf,
    pub mcp_binary_path: PathBuf,
    pub is_dev: bool,
    pub db: Db,
    pub secrets: Arc<Secrets>,
    pub device: DeviceIdentity,
    pub codex: Arc<crate::ai::codex::Codex>,
    pub api_streams: crate::ai::dispatch::ApiStreams,
    pub dictionary: crate::dictionary::DictionaryManager,
    pub host: Arc<dyn ShellHost>,
    pub sync_worker: Arc<SyncWorker>,
    pub sync_controller: Arc<LibrarySyncController>,
    pub(crate) reading_sessions: Mutex<HashMap<String, crate::sync::reader_state::OpenReadingSession>>,
    pub(crate) write_queue: OrderedWriteQueue,
    pub(crate) mcp_notify_watcher: Mutex<Option<notify::RecommendedWatcher>>,
}

impl Core {
    pub fn has_pending_writes(&self) -> bool {
        self.write_queue.has_pending()
    }

    /// Block until every write already submitted to the ordered write queue has
    /// committed to SQLite.
    pub fn flush_pending_writes(&self) {
        self.write_queue.flush();
    }

    /// Forward host OS wake / resume signals to the background sync worker.
    /// Fast no-op while sync is disabled (default).
    pub fn notify_host_resume(&self) {
        self.sync_worker.notify_host_resume();
    }

    /// Stop the background sync worker, cancel in-flight inspections/previews,
    /// invalidate all callbacks, detach bindings, and clear persisted consent
    /// before any local data reset (#370 M5b, without expanding #276).
    pub fn prepare_for_local_reset(&self) -> AppResult<LocalResetPrepReport> {
        self.flush_pending_writes();
        self.sync_controller
            .prepare_for_local_reset(DEFAULT_SHUTDOWN_TIMEOUT)
    }

    /// Drain pending library writes (ensuring final reading position is durable
    /// in SQLite), stop the background sync worker within a bounded timeout,
    /// drop the `.mcp-notify` watcher, and stop child processes before exit.
    pub fn shutdown(&self) {
        self.flush_pending_writes();
        self.sync_controller.shutdown_and_wait(DEFAULT_SHUTDOWN_TIMEOUT);
        self.db.set_local_sync_edit_hook(None);
        let _ = self.sync_worker.shutdown(DEFAULT_SHUTDOWN_TIMEOUT);
        if let Ok(mut guard) = self.mcp_notify_watcher.lock() {
            guard.take();
        }
        self.codex.shutdown();
    }
}

pub fn boot(config: BootConfig, host: Arc<dyn ShellHost>) -> AppResult<Arc<Core>> {
    boot_inner(config, host, None)
}

/// Test-only entry point exercising the exact `host::boot` code path with
/// injected Claude/Codex MCP config paths so tests never touch real `$HOME`.
#[cfg(test)]
pub(crate) fn boot_with_mcp_config_paths(
    config: BootConfig,
    host: Arc<dyn ShellHost>,
    claude_path: Option<&Path>,
    codex_path: Option<&Path>,
) -> AppResult<Arc<Core>> {
    boot_inner(config, host, Some((claude_path, codex_path)))
}

fn boot_inner(
    config: BootConfig,
    host: Arc<dyn ShellHost>,
    mcp_config_paths: Option<(Option<&Path>, Option<&Path>)>,
) -> AppResult<Arc<Core>> {
    // Validate build-time identity, isolated paths, and signed host bundle
    // BEFORE creating directories, initializing logs, opening SQLite, or
    // touching any library or cloud API.
    if let Some(ref expected) = config.expected_identity {
        paths::validate_expected_build_identity(expected).map_err(AppError::Other)?;
    }

    let local_dir = paths::resolve_data_dir_from_base(&config.app_data_base_dir, config.is_dev);

    #[cfg(feature = "macos-sync-test-app")]
    if !config.is_dev {
        let Some(ref expected) = config.expected_identity else {
            return Err(AppError::Other(
                "Quill Sync Test requires explicit expected build identity at boot".to_string(),
            ));
        };
        paths::validate_expected_build_identity(expected).map_err(AppError::Other)?;
        paths::validate_isolated_sync_test_paths(&local_dir, &config.log_dir)
            .map_err(AppError::Other)?;
        crate::sync::icloud::native_macos::verify_signed_mac_host_bundle().map_err(|reason| {
            AppError::Other(format!(
                "Quill Sync Test refused unsigned or mis-entitled host bundle: {reason}"
            ))
        })?;
    }

    // Install the panic hook before anything else so any panic during setup
    // still lands in the log file once logging is active.
    panic_hook::install();
    logging::init_logging(&config.log_dir, config.is_dev)?;

    #[cfg(debug_assertions)]
    if config.is_dev && std::env::var("QUILL_PANIC_TEST").is_ok() {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            panic!("QUILL_PANIC_TEST: intentional panic for smoke testing the panic hook");
        });
    }

    if let Some(pdfium_path) = config.pdfium_path {
        pdfium::set_configured_path(pdfium_path);
    }

    std::fs::create_dir_all(&local_dir)?;

    let device = DeviceIdentity::load_or_create(&local_dir)?;

    let (db, needs_cover_backfill) = Db::init_with_backfill(&local_dir)?;

    if needs_cover_backfill {
        let backfill_db = db.clone();
        std::thread::Builder::new()
            .name("cover-backfill".into())
            .spawn(move || {
                backfill_db.backfill_cover_data();
            })
            .ok();
    }

    log::info!(
        "quill start v{version} os={os} arch={arch} data_dir={data_dir} schema_v={schema}",
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        data_dir = local_dir.display(),
        schema = db.schema_version(),
    );

    let secrets = Arc::new(Secrets::init(&local_dir)?);
    secrets.migrate_from_settings(&db)?;
    crate::ai::migrate_startup(&db, &secrets)?;

    // Single controlled sync worker — strictly dormant (disabled by default) at
    // boot with zero threads spawned and zero Apple ubiquity queries.
    let sync_worker = SyncWorker::new_dormant(
        db.clone(),
        Arc::clone(&secrets),
        Arc::clone(&host),
        config.is_dev,
    );
    let edit_worker = Arc::downgrade(&sync_worker);
    db.set_local_sync_edit_hook(Some(Arc::new(move || {
        if let Some(worker) = edit_worker.upgrade() {
            worker.notify_local_edit();
        }
    })));

    let mcp_notify_path = local_dir.join(".mcp-notify");
    let mcp_worker = Arc::downgrade(&sync_worker);
    let mcp_notify_watcher = mcp::notify::spawn_watcher(
        mcp_notify_path,
        Arc::clone(&host),
        Some(Arc::new(move || {
            if let Some(worker) = mcp_worker.upgrade() {
                worker.notify_mcp_change();
            }
        })),
    );

    match mcp_config_paths {
        Some((claude, codex)) => {
            let binary = config.mcp_binary_path.to_string_lossy().into_owned();
            crate::commands::mcp::repair_legacy_mcp_configs_with_paths(
                config.is_dev,
                &binary,
                claude,
                codex,
            );
        }
        None => {
            crate::commands::mcp::repair_legacy_mcp_configs(
                config.is_dev,
                &config.mcp_binary_path,
            );
        }
    }

    let codex = Arc::new(crate::ai::codex::Codex::new(local_dir.join("codex-workspace")));
    codex.set_host(Arc::clone(&host));

    let dictionary =
        crate::dictionary::DictionaryManager::new(config.dict_path, local_dir.join("dictionaries"));

    let sync_controller = LibrarySyncController::new(
        local_dir.clone(),
        config.is_dev,
        db.clone(),
        Arc::clone(&secrets),
        device.clone(),
        Arc::clone(&host),
        Arc::clone(&sync_worker),
    );

    let core = Arc::new(Core {
        local_dir,
        log_dir: config.log_dir,
        mcp_binary_path: config.mcp_binary_path,
        is_dev: config.is_dev,
        db,
        secrets,
        device,
        codex,
        api_streams: Default::default(),
        dictionary,
        host,
        sync_worker,
        sync_controller: Arc::clone(&sync_controller),
        reading_sessions: Mutex::new(HashMap::new()),
        write_queue: OrderedWriteQueue::new(),
        mcp_notify_watcher: Mutex::new(mcp_notify_watcher),
    });

    // Non-blocking startup resume ONLY when backend controls are enabled AND
    // a confirmed active destination with verified local consent exists.
    // Strictly a zero-thread, zero-I/O no-op for disabled users and ordinary builds.
    sync_controller.maybe_resume_confirmed_destination_async();

    Ok(core)
}
