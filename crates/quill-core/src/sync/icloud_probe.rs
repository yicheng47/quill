//! Isolated opt-in macOS ubiquity container probe (#370 M4a).
//!
//! Verifies whether the system `NSFileManager` ubiquity API resolves Quill's
//! iCloud container off the UI/main thread without touching any library files,
//! guessing container paths, or leaking account details or filesystem paths.

#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::paths::ACTIVE_BUILD_IDENTITY;
#[cfg(any(target_os = "macos", test))]
use crate::paths::{PROD_ICLOUD_CONTAINER_ID, SYNC_TEST_ICLOUD_CONTAINER_ID};

pub const ICLOUD_CONTAINER_ID: &str = ACTIVE_BUILD_IDENTITY.icloud_container_id;
pub const EXPECTED_MAC_BUNDLE_ID: &str = ACTIVE_BUILD_IDENTITY.bundle_id;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcloudProbeStatus {
    /// Signed macOS non-dev app resolved the ubiquity container via NSFileManager.
    Resolved,
    /// System ubiquity API returned nil (signed out, Drive off, or not authorized).
    Unavailable,
    /// Production container access refused because `is_dev` is true.
    RefusedInDev,
    /// Production container access refused because the macOS host bundle is not `com.wycstudios.quill`.
    RefusedUnbundled,
    /// Non-macOS platform (e.g. Windows, Linux).
    UnsupportedPlatform,
    /// System ubiquity query did not return within the bounded timeout.
    TimedOut,
}

impl IcloudProbeStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Unavailable => "unavailable",
            Self::RefusedInDev => "refused_in_dev",
            Self::RefusedUnbundled => "refused_unbundled",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IcloudProbeOutcome {
    pub status: IcloudProbeStatus,
    pub container_id: String,
    pub off_main_thread: bool,
}

#[cfg(target_os = "macos")]
pub(crate) fn is_off_main_thread() -> bool {
    // SAFETY: `pthread_main_np` is a thread-safe Darwin libc function with no
    // preconditions; it returns 1 on the main thread and 0 on worker threads.
    unsafe { libc::pthread_main_np() == 0 }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn is_off_main_thread() -> bool {
    true
}

#[cfg(target_os = "macos")]
pub(crate) fn is_expected_mac_bundle() -> bool {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::NSBundle;

    autoreleasepool(|_| {
        let bundle_id = NSBundle::mainBundle()
            .bundleIdentifier()
            .map(|id| id.to_string());
        bundle_id.as_deref() == Some(EXPECTED_MAC_BUNDLE_ID)
    })
}

/// Verify that a system-returned macOS ubiquity container URL path actually
/// names the requested container (e.g. `iCloud~com~wycstudios~quill~test` for
/// `iCloud.com.wycstudios.quill.test`) and NEVER aliases the production
/// container when probing the isolated sync-test container.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_expected_container_url_path(path: &Path, container_id: &str) -> bool {
    let Some(leaf) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let tilde_name = container_id.replace('.', "~");
    if container_id == SYNC_TEST_ICLOUD_CONTAINER_ID
        && (leaf == PROD_ICLOUD_CONTAINER_ID || leaf == "iCloud~com~wycstudios~quill")
    {
        return false;
    }
    leaf == tilde_name || leaf == container_id
}

#[cfg(target_os = "macos")]
fn resolve_macos_ubiquity_container(container_id: &str) -> IcloudProbeStatus {
    use std::path::PathBuf;

    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSFileManager, NSString};

    if container_id != ICLOUD_CONTAINER_ID {
        return IcloudProbeStatus::RefusedUnbundled;
    }
    if ACTIVE_BUILD_IDENTITY.is_sync_test_app && container_id == PROD_ICLOUD_CONTAINER_ID {
        return IcloudProbeStatus::RefusedUnbundled;
    }
    if !is_expected_mac_bundle()
        || !crate::sync::icloud::native_macos::is_signed_and_entitled_mac_app()
    {
        return IcloudProbeStatus::RefusedUnbundled;
    }

    autoreleasepool(|_| {
        let fm = NSFileManager::defaultManager();
        let ns_container = NSString::from_str(container_id);
        let Some(url) = fm.URLForUbiquityContainerIdentifier(Some(&ns_container)) else {
            return IcloudProbeStatus::Unavailable;
        };
        if !url.isFileURL() {
            return IcloudProbeStatus::Unavailable;
        }
        let Some(ns_path) = url.path() else {
            return IcloudProbeStatus::Unavailable;
        };
        let resolved_path = PathBuf::from(ns_path.to_string());
        if !is_expected_container_url_path(&resolved_path, container_id) {
            return IcloudProbeStatus::RefusedUnbundled;
        }
        match std::fs::symlink_metadata(&resolved_path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                IcloudProbeStatus::Unavailable
            }
            Ok(_) => IcloudProbeStatus::Resolved,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => IcloudProbeStatus::Resolved,
            Err(_) => IcloudProbeStatus::Unavailable,
        }
    })
}

fn outcome(status: IcloudProbeStatus, off_main_thread: bool) -> IcloudProbeOutcome {
    IcloudProbeOutcome {
        status,
        container_id: ICLOUD_CONTAINER_ID.to_string(),
        off_main_thread,
    }
}

fn probe_with_runner<F>(
    is_dev: bool,
    timeout: Duration,
    platform_supported: bool,
    resolve_fn: F,
) -> IcloudProbeOutcome
where
    F: FnOnce(&str) -> IcloudProbeStatus + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<(IcloudProbeStatus, bool)>(1);
    let spawned = std::thread::Builder::new()
        .name("icloud-container-probe".into())
        .spawn(move || {
            let off_main = is_off_main_thread();
            let status = if is_dev {
                IcloudProbeStatus::RefusedInDev
            } else if !platform_supported {
                IcloudProbeStatus::UnsupportedPlatform
            } else if !off_main {
                IcloudProbeStatus::Unavailable
            } else {
                resolve_fn(ICLOUD_CONTAINER_ID)
            };
            let _ = tx.send((status, off_main));
        });

    if spawned.is_err() {
        let fallback = if is_dev {
            IcloudProbeStatus::RefusedInDev
        } else if !platform_supported {
            IcloudProbeStatus::UnsupportedPlatform
        } else {
            IcloudProbeStatus::Unavailable
        };
        return outcome(fallback, is_off_main_thread());
    }

    match rx.recv_timeout(timeout) {
        Ok((status, off_main)) => outcome(status, off_main),
        Err(mpsc::RecvTimeoutError::Timeout) => outcome(IcloudProbeStatus::TimedOut, true),
        Err(mpsc::RecvTimeoutError::Disconnected) => outcome(IcloudProbeStatus::Unavailable, true),
    }
}

/// Opt-in bounded probe for Quill's macOS iCloud Drive ubiquity container.
/// Executes the system ubiquity check on a dedicated worker thread off the
/// caller/UI thread and never reads or writes library data.
pub fn probe_icloud_container_blocking(is_dev: bool) -> IcloudProbeOutcome {
    #[cfg(target_os = "macos")]
    {
        probe_with_runner(
            is_dev,
            DEFAULT_PROBE_TIMEOUT,
            true,
            resolve_macos_ubiquity_container,
        )
    }

    #[cfg(not(target_os = "macos"))]
    {
        probe_with_runner(is_dev, DEFAULT_PROBE_TIMEOUT, false, |_| {
            IcloudProbeStatus::UnsupportedPlatform
        })
    }
}

/// Opt-in bounded probe for Quill's macOS iCloud Drive ubiquity container.
/// Always runs off the caller/UI thread and never reads or writes library data.
pub async fn probe_icloud_container(is_dev: bool) -> IcloudProbeOutcome {
    tokio::task::spawn_blocking(move || probe_icloud_container_blocking(is_dev))
        .await
        .unwrap_or_else(|_| outcome(IcloudProbeStatus::Unavailable, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn refuses_dev_builds_without_calling_resolver() {
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);

        let res = probe_with_runner(true, Duration::from_secs(1), true, move |_| {
            called_clone.store(true, Ordering::SeqCst);
            IcloudProbeStatus::Resolved
        });

        assert_eq!(res.status, IcloudProbeStatus::RefusedInDev);
        assert_eq!(res.container_id, ICLOUD_CONTAINER_ID);
        assert!(res.off_main_thread);
        assert!(
            !called.load(Ordering::SeqCst),
            "dev guard must refuse before invoking the native ubiquity resolver"
        );
    }

    #[test]
    fn reports_unsupported_platform_without_calling_resolver() {
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);

        let res = probe_with_runner(false, Duration::from_secs(1), false, move |_| {
            called_clone.store(true, Ordering::SeqCst);
            IcloudProbeStatus::Resolved
        });

        assert_eq!(res.status, IcloudProbeStatus::UnsupportedPlatform);
        assert_eq!(res.container_id, ICLOUD_CONTAINER_ID);
        assert!(res.off_main_thread);
        assert!(!called.load(Ordering::SeqCst));
    }

    #[test]
    fn maps_native_probe_results_and_runs_off_main_thread() {
        let caller_thread_id = std::thread::current().id();
        let resolved = probe_with_runner(false, Duration::from_secs(1), true, move |id| {
            assert_eq!(id, ICLOUD_CONTAINER_ID);
            assert_ne!(std::thread::current().id(), caller_thread_id);
            assert_eq!(std::thread::current().name(), Some("icloud-container-probe"));
            assert!(is_off_main_thread());
            IcloudProbeStatus::Resolved
        });
        assert_eq!(resolved.status, IcloudProbeStatus::Resolved);
        assert!(resolved.off_main_thread);

        let unavailable = probe_with_runner(false, Duration::from_secs(1), true, |_| {
            IcloudProbeStatus::Unavailable
        });
        assert_eq!(unavailable.status, IcloudProbeStatus::Unavailable);
        assert!(unavailable.off_main_thread);

        let unbundled = probe_with_runner(false, Duration::from_secs(1), true, |_| {
            IcloudProbeStatus::RefusedUnbundled
        });
        assert_eq!(unbundled.status, IcloudProbeStatus::RefusedUnbundled);
        assert!(unbundled.off_main_thread);
    }

    #[test]
    fn panicking_resolver_returns_bounded_unavailable_without_private_data() {
        let res = probe_with_runner(false, Duration::from_secs(1), true, |_| {
            std::panic::resume_unwind(Box::new(
                "/Users/secret-account/Library/Mobile Documents/iCloud~com~wycstudios~quill user@example.com",
            ));
        });

        assert_eq!(res.status, IcloudProbeStatus::Unavailable);
        assert_eq!(res.container_id, ICLOUD_CONTAINER_ID);
        assert!(res.off_main_thread);

        let serialized = serde_json::to_string(&res).unwrap();
        assert!(!serialized.contains("/Users/"));
        assert!(!serialized.contains("secret-account"));
        assert!(!serialized.contains("Mobile Documents"));
        assert!(!serialized.contains("user@example.com"));
    }

    #[test]
    fn bounds_hanging_system_probe_with_timeout() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let res = probe_with_runner(false, Duration::from_millis(25), true, move |_| {
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            IcloudProbeStatus::Resolved
        });
        let _ = release_tx.send(());

        assert_eq!(res.status, IcloudProbeStatus::TimedOut);
        assert_eq!(res.container_id, ICLOUD_CONTAINER_ID);
        assert!(res.off_main_thread);
    }

    #[test]
    fn serialized_outcome_contains_only_bounded_fields() {
        let val = serde_json::to_value(outcome(IcloudProbeStatus::Resolved, true)).unwrap();
        let obj = val.as_object().unwrap();
        assert_eq!(obj.len(), 3);
        assert_eq!(obj.get("status").and_then(|v| v.as_str()), Some("resolved"));
        assert_eq!(
            obj.get("containerId").and_then(|v| v.as_str()),
            Some(ICLOUD_CONTAINER_ID)
        );
        assert_eq!(
            obj.get("offMainThread").and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn blocking_probe_enforces_dev_and_host_guards_off_main_thread() {
        let dev = probe_icloud_container_blocking(true);
        assert_eq!(dev.status, IcloudProbeStatus::RefusedInDev);
        assert_eq!(dev.container_id, ICLOUD_CONTAINER_ID);
        assert!(dev.off_main_thread);

        let non_dev = probe_icloud_container_blocking(false);
        #[cfg(target_os = "macos")]
        assert_eq!(non_dev.status, IcloudProbeStatus::RefusedUnbundled);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(non_dev.status, IcloudProbeStatus::UnsupportedPlatform);
        assert!(non_dev.off_main_thread);
    }

    #[tokio::test]
    async fn async_probe_enforces_dev_and_host_guards() {
        let dev = probe_icloud_container(true).await;
        assert_eq!(dev.status, IcloudProbeStatus::RefusedInDev);
        assert_eq!(dev.container_id, ICLOUD_CONTAINER_ID);
        assert!(dev.off_main_thread);

        let non_dev = probe_icloud_container(false).await;
        #[cfg(target_os = "macos")]
        assert_eq!(
            non_dev.status,
            IcloudProbeStatus::RefusedUnbundled,
            "unbundled cargo test binary must never hit production iCloud"
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(non_dev.status, IcloudProbeStatus::UnsupportedPlatform);
        assert!(non_dev.off_main_thread);
    }

    #[test]
    fn container_url_path_matches_exact_container_and_rejects_production_aliasing() {
        assert!(is_expected_container_url_path(
            Path::new("/Users/tester/Library/Mobile Documents/iCloud~com~wycstudios~quill~test"),
            SYNC_TEST_ICLOUD_CONTAINER_ID
        ));
        assert!(is_expected_container_url_path(
            Path::new("/Users/tester/Library/Mobile Documents/iCloud.com.wycstudios.quill.test"),
            SYNC_TEST_ICLOUD_CONTAINER_ID
        ));
        assert!(!is_expected_container_url_path(
            Path::new("/Users/tester/Library/Mobile Documents/iCloud~com~wycstudios~quill"),
            SYNC_TEST_ICLOUD_CONTAINER_ID
        ));
        assert!(!is_expected_container_url_path(
            Path::new("/Users/tester/Library/Mobile Documents/iCloud.com.wycstudios.quill"),
            SYNC_TEST_ICLOUD_CONTAINER_ID
        ));
        assert!(is_expected_container_url_path(
            Path::new("/Users/tester/Library/Mobile Documents/iCloud~com~wycstudios~quill"),
            PROD_ICLOUD_CONTAINER_ID
        ));
        assert!(!is_expected_container_url_path(
            Path::new("/Users/tester/Library/Mobile Documents/iCloud~com~wycstudios~quill~test"),
            PROD_ICLOUD_CONTAINER_ID
        ));
    }

    #[test]
    fn probe_constants_follow_compile_time_build_variant() {
        #[cfg(not(feature = "macos-sync-test-app"))]
        {
            assert_eq!(ICLOUD_CONTAINER_ID, PROD_ICLOUD_CONTAINER_ID);
            assert_eq!(EXPECTED_MAC_BUNDLE_ID, crate::paths::PROD_IDENTIFIER);
        }
        #[cfg(feature = "macos-sync-test-app")]
        {
            assert_eq!(ICLOUD_CONTAINER_ID, SYNC_TEST_ICLOUD_CONTAINER_ID);
            assert_eq!(EXPECTED_MAC_BUNDLE_ID, crate::paths::SYNC_TEST_IDENTIFIER);
            assert_ne!(ICLOUD_CONTAINER_ID, PROD_ICLOUD_CONTAINER_ID);
            assert_ne!(EXPECTED_MAC_BUNDLE_ID, crate::paths::PROD_IDENTIFIER);
        }
    }
}
