use std::path::{Path, PathBuf};
use std::sync::Arc;

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use quill_core::error::{AppError, AppResult};
use quill_core::{boot, paths, BootConfig, Core, ShellHost};

#[napi(object)]
pub struct JsBootConfig {
    pub app_data_base_dir: String,
    pub log_dir: String,
    pub is_dev: bool,
    pub mcp_binary_path: String,
    pub pdfium_path: Option<String>,
    pub dict_path: Option<String>,
    pub expected_variant: Option<String>,
    pub expected_bundle_id: Option<String>,
    pub expected_icloud_container_id: Option<String>,
}

#[napi(object)]
pub struct JsBuildIdentity {
    pub variant: String,
    pub product_name: String,
    pub bundle_id: String,
    pub dev_bundle_id: String,
    pub icloud_container_id: String,
    pub team_id: String,
    pub application_identifier: String,
    pub is_sync_test_app: bool,
    pub is_nightly_icloud: bool,
}

#[napi(object)]
pub struct JsHostVerificationResult {
    pub ok: bool,
    pub reason: String,
    pub bundle_id: String,
    pub icloud_container_id: String,
}

#[napi(object)]
#[derive(Clone)]
pub struct JsHostEvent {
    pub kind: String,
    pub window: Option<String>,
    pub event: Option<String>,
    pub payload_json: Option<String>,
    pub target: Option<String>,
}

type HostCallback = ThreadsafeFunction<JsHostEvent, (), JsHostEvent, Status, false, true>;

struct NodeHost {
    callback: HostCallback,
}

impl NodeHost {
    fn send(&self, event: JsHostEvent) {
        let status = self.callback.call(event, ThreadsafeFunctionCallMode::NonBlocking);
        if status != Status::Ok && status != Status::Closing {
            log::warn!("quill-node: host callback failed with status {status:?}");
        }
    }
}

impl ShellHost for NodeHost {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.send(JsHostEvent {
            kind: "emit".to_string(),
            window: None,
            event: Some(event.to_string()),
            payload_json: Some(payload.to_string()),
            target: None,
        });
    }

    fn emit_to(&self, window: &str, event: &str, payload: serde_json::Value) {
        self.send(JsHostEvent {
            kind: "emit_to".to_string(),
            window: Some(window.to_string()),
            event: Some(event.to_string()),
            payload_json: Some(payload.to_string()),
            target: None,
        });
    }

    fn open_url(&self, url: &str) -> AppResult<()> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(AppError::Other(format!("Unsupported URL scheme: {url}")));
        }
        self.send(JsHostEvent {
            kind: "open_url".to_string(),
            window: None,
            event: None,
            payload_json: None,
            target: Some(url.to_string()),
        });
        Ok(())
    }

    fn reveal_path(&self, path: &Path) -> AppResult<()> {
        if !path.exists() {
            return Err(AppError::Other(format!(
                "Path does not exist: {}",
                path.display()
            )));
        }
        self.send(JsHostEvent {
            kind: "reveal_path".to_string(),
            window: None,
            event: None,
            payload_json: None,
            target: Some(path.to_string_lossy().into_owned()),
        });
        Ok(())
    }
}

async fn boot_blocking(config: BootConfig, host: Arc<dyn ShellHost>) -> Result<Arc<Core>> {
    tokio::task::spawn_blocking(move || boot(config, host))
        .await
        .map_err(|e| Error::from_reason(format!("Core boot task failed: {e}")))?
        .map_err(|e| Error::from_reason(e.to_string()))
}

fn collect_media_roots(core: &Core) -> Vec<String> {
    let mut roots = Vec::new();
    let mut push_root = |path: PathBuf| {
        for candidate in [std::fs::canonicalize(&path).ok(), Some(path)]
            .into_iter()
            .flatten()
        {
            let s = candidate.to_string_lossy().into_owned();
            if !roots.contains(&s) {
                roots.push(s);
            }
        }
    };

    push_root(core.local_dir.clone());
    push_root(core.db.data_dir.clone());
    roots
}

#[napi]
pub struct QuillCore {
    inner: Arc<Core>,
}

fn parse_expected_identity(config: &JsBootConfig) -> Result<Option<paths::ExpectedBuildIdentity>> {
    match (
        config.expected_variant.as_ref(),
        config.expected_bundle_id.as_ref(),
        config.expected_icloud_container_id.as_ref(),
    ) {
        (Some(variant), Some(bundle_id), Some(icloud_container_id)) => {
            Ok(Some(paths::ExpectedBuildIdentity {
                variant: variant.clone(),
                bundle_id: bundle_id.clone(),
                icloud_container_id: icloud_container_id.clone(),
            }))
        }
        (None, None, None) => {
            if cfg!(feature = "macos-sync-test-app") {
                Err(Error::from_reason(
                    "Quill Sync Test requires expectedVariant, expectedBundleId, and expectedIcloudContainerId",
                ))
            } else if cfg!(feature = "macos-nightly-icloud") {
                Err(Error::from_reason(
                    "Quill Mac Nightly iCloud requires expectedVariant, expectedBundleId, and expectedIcloudContainerId",
                ))
            } else {
                Ok(None)
            }
        }
        _ => Err(Error::from_reason(
            "Incomplete expected build identity in BootConfig",
        )),
    }
}

#[napi]
impl QuillCore {
    #[napi]
    pub fn boot<'env>(
        env: &'env Env,
        config: JsBootConfig,
        on_host_event: Function<'env, JsHostEvent, ()>,
    ) -> Result<PromiseRaw<'env, QuillCore>> {
        let _ = paths::build_identity_marker();
        if cfg!(feature = "macos-sync-test-app") && config.is_dev {
            return Err(Error::from_reason(
                "Quill Sync Test refuses development/unpackaged mode",
            ));
        }
        if cfg!(feature = "macos-nightly-icloud") && config.is_dev {
            return Err(Error::from_reason(
                "Quill Mac Nightly iCloud refuses development/unpackaged mode",
            ));
        }
        let expected_identity = parse_expected_identity(&config)?;
        if let Some(ref expected) = expected_identity {
            paths::validate_expected_build_identity(expected).map_err(Error::from_reason)?;
        }
        let tsfn: HostCallback = on_host_event
            .build_threadsafe_function::<JsHostEvent>()
            .weak::<true>()
            .build()?;
        let host = Arc::new(NodeHost { callback: tsfn });
        let boot_config = BootConfig {
            app_data_base_dir: PathBuf::from(config.app_data_base_dir),
            log_dir: PathBuf::from(config.log_dir),
            is_dev: config.is_dev,
            mcp_binary_path: PathBuf::from(config.mcp_binary_path),
            pdfium_path: config.pdfium_path.map(PathBuf::from),
            dict_path: config.dict_path.map(PathBuf::from),
            expected_identity,
        };
        env.spawn_future(async move {
            let core = boot_blocking(boot_config, host).await?;
            Ok(QuillCore { inner: core })
        })
    }

    #[napi]
    pub fn dispatch<'env>(
        &self,
        env: &'env Env,
        command: String,
        args_json: String,
    ) -> Result<PromiseRaw<'env, String>> {
        // Submit synchronously on the JS main thread so ordered SQLite writes
        // enqueue in exact IPC arrival order before entering the async pool.
        let fut = quill_core::dispatch(Arc::clone(&self.inner), &command, &args_json);
        env.spawn_future(async move {
            let value = fut
                .await
                .map_err(|e| Error::from_reason(e.to_string()))?;
            serde_json::to_string(&value)
                .map_err(|e| Error::from_reason(format!("Serialize dispatch result: {e}")))
        })
    }

    #[napi]
    pub async fn allowed_media_roots(&self) -> Result<Vec<String>> {
        let core = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || collect_media_roots(&core))
            .await
            .map_err(|e| Error::from_reason(format!("Media roots task failed: {e}")))
    }

    #[napi]
    pub fn local_dir(&self) -> String {
        self.inner.local_dir.to_string_lossy().into_owned()
    }

    #[napi]
    pub fn log_dir(&self) -> String {
        self.inner.log_dir.to_string_lossy().into_owned()
    }

    /// Notify the background sync worker that the host machine woke from sleep
    /// or resumed. Fast no-op while library sync is disabled (the default).
    #[napi]
    pub fn notify_host_resume(&self) {
        self.inner.notify_host_resume();
    }

    /// Flush queued library writes, stop the sync worker within a bounded
    /// timeout, and stop child processes such as the Codex app server before
    /// the desktop app exits.
    #[napi]
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}

#[napi(object)]
pub struct JsIcloudProbeOutcome {
    pub status: String,
    pub container_id: String,
    pub off_main_thread: bool,
}

#[napi]
pub fn get_build_identity() -> JsBuildIdentity {
    let _ = paths::build_identity_marker();
    let id = paths::ACTIVE_BUILD_IDENTITY;
    JsBuildIdentity {
        variant: id.variant.to_string(),
        product_name: id.product_name.to_string(),
        bundle_id: id.bundle_id.to_string(),
        dev_bundle_id: id.dev_bundle_id.to_string(),
        icloud_container_id: id.icloud_container_id.to_string(),
        team_id: id.team_id.to_string(),
        application_identifier: id.application_identifier.to_string(),
        is_sync_test_app: id.is_sync_test_app,
        is_nightly_icloud: id.is_nightly_icloud,
    }
}

#[napi]
pub fn verify_signed_host_bundle(is_dev: bool) -> JsHostVerificationResult {
    let id = paths::ACTIVE_BUILD_IDENTITY;
    if is_dev {
        return JsHostVerificationResult {
            ok: false,
            reason: "refused_in_dev".to_string(),
            bundle_id: id.bundle_id.to_string(),
            icloud_container_id: id.icloud_container_id.to_string(),
        };
    }
    #[cfg(target_os = "macos")]
    {
        match quill_core::sync::icloud::native_macos::verify_signed_mac_host_bundle() {
            Ok(()) => JsHostVerificationResult {
                ok: true,
                reason: "ok".to_string(),
                bundle_id: id.bundle_id.to_string(),
                icloud_container_id: id.icloud_container_id.to_string(),
            },
            Err(reason) => JsHostVerificationResult {
                ok: false,
                reason: reason.to_string(),
                bundle_id: id.bundle_id.to_string(),
                icloud_container_id: id.icloud_container_id.to_string(),
            },
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        JsHostVerificationResult {
            ok: false,
            reason: "unsupported_platform".to_string(),
            bundle_id: id.bundle_id.to_string(),
            icloud_container_id: id.icloud_container_id.to_string(),
        }
    }
}

#[napi]
pub fn resolve_default_log_dir(is_dev: bool) -> String {
    paths::resolve_log_dir(is_dev)
        .to_string_lossy()
        .into_owned()
}

#[napi]
pub fn probe_icloud_container_sync(is_dev: bool) -> JsIcloudProbeOutcome {
    let outcome = quill_core::sync::icloud_probe::probe_icloud_container_blocking(is_dev);
    JsIcloudProbeOutcome {
        status: outcome.status.as_str().to_string(),
        container_id: outcome.container_id,
        off_main_thread: outcome.off_main_thread,
    }
}

#[napi]
pub async fn probe_icloud_container(is_dev: bool) -> Result<JsIcloudProbeOutcome> {
    let outcome = quill_core::sync::icloud_probe::probe_icloud_container(is_dev).await;
    Ok(JsIcloudProbeOutcome {
        status: outcome.status.as_str().to_string(),
        container_id: outcome.container_id,
        off_main_thread: outcome.off_main_thread,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct NoopHost;

    impl ShellHost for NoopHost {
        fn emit(&self, _event: &str, _payload: serde_json::Value) {}
        fn emit_to(&self, _window: &str, _event: &str, _payload: serde_json::Value) {}
        fn open_url(&self, _url: &str) -> AppResult<()> {
            Ok(())
        }
        fn reveal_path(&self, _path: &Path) -> AppResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn boot_blocking_runs_off_runtime_and_rejects_unwritable_paths() {
        let dir = TempDir::new().unwrap();
        let file_blocking_dir = dir.path().join("not-a-dir");
        std::fs::write(&file_blocking_dir, b"occupied").unwrap();

        let bad_config = BootConfig {
            app_data_base_dir: file_blocking_dir,
            log_dir: dir.path().join("logs"),
            is_dev: true,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: None,
        };
        let err = boot_blocking(bad_config, Arc::new(NoopHost))
            .await
            .err()
            .expect("boot against file path should fail cleanly");
        assert!(!err.reason.is_empty());
    }

    #[tokio::test]
    async fn collect_media_roots_includes_local_app_data_only() {
        let dir = TempDir::new().unwrap();
        let config = BootConfig {
            app_data_base_dir: dir.path().join("appdata"),
            log_dir: dir.path().join("logs"),
            is_dev: true,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: None,
        };
        let core = boot_blocking(config, Arc::new(NoopHost)).await.unwrap();

        let core_clone = Arc::clone(&core);
        let roots = tokio::task::spawn_blocking(move || collect_media_roots(&core_clone))
            .await
            .unwrap();
        let expected_dev_id = paths::ACTIVE_BUILD_IDENTITY.dev_bundle_id;
        assert!(roots.iter().any(|r| r.contains(expected_dev_id)));
        assert!(
            roots.iter().all(|r| !r.contains("Mobile Documents")),
            "media roots must not include iCloud Mobile Documents: {roots:?}"
        );
    }

    #[tokio::test]
    async fn disabled_by_default_boot_host_resume_and_bounded_shutdown_are_safe_noops() {
        let dir = TempDir::new().unwrap();
        let config = BootConfig {
            app_data_base_dir: dir.path().join("appdata"),
            log_dir: dir.path().join("logs"),
            is_dev: true,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: None,
        };
        let core = boot_blocking(config, Arc::new(NoopHost)).await.unwrap();
        assert!(!core.sync_worker.is_active());
        assert_eq!(
            core.sync_worker.status().state,
            quill_core::sync::worker::WorkerState::Disabled
        );

        // Resume wakeup and shutdown must be fast, safe no-ops while sync is disabled.
        core.notify_host_resume();
        assert!(!core.sync_worker.is_active());
        assert_eq!(core.sync_worker.status().completed_passes, 0);
        core.shutdown();
    }

    #[tokio::test]
    async fn probe_icloud_container_refuses_dev_and_unbundled_hosts() {
        let expected_container = paths::ACTIVE_BUILD_IDENTITY.icloud_container_id;
        let dev = probe_icloud_container(true).await.unwrap();
        assert_eq!(dev.status, "refused_in_dev");
        assert_eq!(dev.container_id, expected_container);
        assert!(dev.off_main_thread);

        let non_dev = probe_icloud_container(false).await.unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(non_dev.status, "refused_unbundled");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(non_dev.status, "unsupported_platform");
        assert_eq!(non_dev.container_id, expected_container);
        assert!(non_dev.off_main_thread);

        let sync_dev = probe_icloud_container_sync(true);
        assert_eq!(sync_dev.status, "refused_in_dev");
        assert_eq!(sync_dev.container_id, expected_container);
        assert!(sync_dev.off_main_thread);

        let sync_non_dev = probe_icloud_container_sync(false);
        #[cfg(target_os = "macos")]
        assert_eq!(sync_non_dev.status, "refused_unbundled");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(sync_non_dev.status, "unsupported_platform");
        assert_eq!(sync_non_dev.container_id, expected_container);
        assert!(sync_non_dev.off_main_thread);
    }

    #[tokio::test]
    async fn library_sync_dispatch_stays_disabled_and_fails_closed_through_native_core() {
        let dir = TempDir::new().unwrap();
        let config = BootConfig {
            app_data_base_dir: dir.path().join("appdata"),
            log_dir: dir.path().join("logs"),
            is_dev: true,
            mcp_binary_path: dir.path().join("quill-mcp"),
            pdfium_path: None,
            dict_path: None,
            expected_identity: None,
        };
        let core = boot_blocking(config, Arc::new(NoopHost)).await.unwrap();

        let status_val = quill_core::dispatch(
            Arc::clone(&core),
            "library_sync_get_status",
            "{}",
        )
        .await
        .expect("library_sync_get_status should succeed locally");
        assert_eq!(status_val["controlsEnabled"], serde_json::json!(false));
        assert_eq!(status_val["state"], serde_json::json!("disabled"));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(status_val["platformSupported"], serde_json::json!(true));
            assert_eq!(
                status_val["disabledReason"],
                serde_json::json!("pending_qualification")
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(status_val["platformSupported"], serde_json::json!(false));
            assert_eq!(
                status_val["disabledReason"],
                serde_json::json!("unsupported_platform")
            );
        }

        // Mutating / inspection sync commands MUST fail closed on ordinary builds & Windows.
        #[cfg(target_os = "macos")]
        let expected_disabled_err = "sync_error:pending_qualification";
        #[cfg(not(target_os = "macos"))]
        let expected_disabled_err = "sync_error:unsupported_platform";

        let check_err = quill_core::dispatch(
            Arc::clone(&core),
            "library_sync_check_icloud",
            "{}",
        )
        .await
        .expect_err("library_sync_check_icloud must fail closed when disabled");
        assert_eq!(check_err.to_string(), expected_disabled_err);

        let confirm_err = quill_core::dispatch(
            Arc::clone(&core),
            "library_sync_confirm",
            r#"{"previewHandle":"fake"}"#,
        )
        .await
        .expect_err("library_sync_confirm must fail closed when disabled");
        assert_eq!(confirm_err.to_string(), expected_disabled_err);

        core.shutdown();
    }

    #[tokio::test]
    async fn build_identity_and_mismatch_guards_fail_closed_before_touching_disk() {
        let id = get_build_identity();
        assert_eq!(id.variant, paths::ACTIVE_BUILD_IDENTITY.variant);
        assert_eq!(id.bundle_id, paths::ACTIVE_BUILD_IDENTITY.bundle_id);
        assert_eq!(
            id.icloud_container_id,
            paths::ACTIVE_BUILD_IDENTITY.icloud_container_id
        );
        assert_eq!(
            id.is_sync_test_app,
            paths::ACTIVE_BUILD_IDENTITY.is_sync_test_app
        );
        assert_eq!(
            id.is_nightly_icloud,
            paths::ACTIVE_BUILD_IDENTITY.is_nightly_icloud
        );

        let verify_dev = verify_signed_host_bundle(true);
        assert!(!verify_dev.ok);
        assert_eq!(verify_dev.reason, "refused_in_dev");

        let verify_unbundled = verify_signed_host_bundle(false);
        assert!(!verify_unbundled.ok);
        #[cfg(target_os = "macos")]
        assert_eq!(verify_unbundled.reason, "bundle_identifier_mismatch");

        // Mismatched expected identity must fail closed BEFORE creating local_dir or log_dir.
        let dir = TempDir::new().unwrap();
        let appdata = dir.path().join("appdata");
        let logs = dir.path().join("logs");
        let wrong_identity = paths::ExpectedBuildIdentity {
            variant: if paths::ACTIVE_BUILD_IDENTITY.is_sync_test_app {
                paths::STANDARD_BUILD_VARIANT.to_string()
            } else {
                paths::SYNC_TEST_BUILD_VARIANT.to_string()
            },
            bundle_id: if paths::ACTIVE_BUILD_IDENTITY.is_sync_test_app {
                paths::PROD_IDENTIFIER.to_string()
            } else {
                paths::SYNC_TEST_IDENTIFIER.to_string()
            },
            icloud_container_id: if paths::ACTIVE_BUILD_IDENTITY.is_sync_test_app {
                paths::PROD_ICLOUD_CONTAINER_ID.to_string()
            } else {
                paths::SYNC_TEST_ICLOUD_CONTAINER_ID.to_string()
            },
        };
        let err = boot_blocking(
            BootConfig {
                app_data_base_dir: appdata.clone(),
                log_dir: logs.clone(),
                is_dev: true,
                mcp_binary_path: dir.path().join("quill-mcp"),
                pdfium_path: None,
                dict_path: None,
                expected_identity: Some(wrong_identity),
            },
            Arc::new(NoopHost),
        )
        .await
        .err()
        .expect("mismatched expected identity must fail closed");
        assert!(err.reason.contains("mismatch"));
        assert!(!appdata.exists());
        assert!(!logs.exists());

        #[cfg(feature = "macos-nightly-icloud")]
        {
            const {
                assert!(!quill_core::sync::controller::MAC_REAL_ICLOUD_QUALIFIED);
            }
            assert_eq!(id.variant, paths::NIGHTLY_ICLOUD_BUILD_VARIANT);
            assert!(id.is_nightly_icloud);
            assert!(!id.is_sync_test_app);
            assert_eq!(id.bundle_id, paths::PROD_IDENTIFIER);
            assert_eq!(id.icloud_container_id, paths::PROD_ICLOUD_CONTAINER_ID);

            // Missing expected identity fails closed in parse_expected_identity.
            let missing_cfg = JsBootConfig {
                app_data_base_dir: dir.path().join("missing-id-app").to_string_lossy().into_owned(),
                log_dir: dir.path().join("missing-id-logs").to_string_lossy().into_owned(),
                is_dev: false,
                mcp_binary_path: dir.path().join("quill-mcp").to_string_lossy().into_owned(),
                pdfium_path: None,
                dict_path: None,
                expected_variant: None,
                expected_bundle_id: None,
                expected_icloud_container_id: None,
            };
            assert!(parse_expected_identity(&missing_cfg).is_err());

            // Standard expected identity mismatched against nightly addon fails closed before touching disk.
            let std_appdata = dir.path().join("std-mismatch-appdata");
            let std_logs = dir.path().join("std-mismatch-logs");
            let std_err = boot_blocking(
                BootConfig {
                    app_data_base_dir: std_appdata.clone(),
                    log_dir: std_logs.clone(),
                    is_dev: false,
                    mcp_binary_path: dir.path().join("quill-mcp"),
                    pdfium_path: None,
                    dict_path: None,
                    expected_identity: Some(paths::ExpectedBuildIdentity {
                        variant: paths::STANDARD_BUILD_VARIANT.to_string(),
                        bundle_id: paths::PROD_IDENTIFIER.to_string(),
                        icloud_container_id: paths::PROD_ICLOUD_CONTAINER_ID.to_string(),
                    }),
                },
                Arc::new(NoopHost),
            )
            .await
            .err()
            .expect("standard expected identity must fail closed on nightly addon");
            assert!(std_err.reason.contains("mismatch"));
            assert!(!std_appdata.exists());
            assert!(!std_logs.exists());
        }

        #[cfg(feature = "macos-sync-test-app")]
        {
            // Packaged sync-test boot outside signed bundle must fail closed before touching disk.
            let pkg_appdata = dir.path().join("pkg-appdata");
            let pkg_logs = dir
                .path()
                .join("pkg-logs")
                .join(paths::SYNC_TEST_IDENTIFIER);
            let pkg_err = boot_blocking(
                BootConfig {
                    app_data_base_dir: pkg_appdata.clone(),
                    log_dir: pkg_logs.clone(),
                    is_dev: false,
                    mcp_binary_path: dir.path().join("quill-mcp"),
                    pdfium_path: None,
                    dict_path: None,
                    expected_identity: Some(paths::ExpectedBuildIdentity::active()),
                },
                Arc::new(NoopHost),
            )
            .await
            .err()
            .expect("unsigned/unbundled sync-test packaged boot must fail closed");
            assert!(pkg_err.reason.contains("unsigned or mis-entitled"));
            assert!(!pkg_appdata.exists());
            assert!(!pkg_logs.exists());
        }
    }
}
