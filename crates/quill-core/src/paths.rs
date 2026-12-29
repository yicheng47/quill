use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

#[cfg(all(feature = "macos-sync-test-app", not(target_os = "macos")))]
compile_error!("Cargo feature `macos-sync-test-app` is macOS-only");

#[cfg(all(feature = "macos-sync-test-app", feature = "sync-local-test-backend"))]
compile_error!("Cargo features `macos-sync-test-app` and `sync-local-test-backend` are mutually exclusive");

#[cfg(all(feature = "macos-nightly-icloud", not(target_os = "macos")))]
compile_error!("Cargo feature `macos-nightly-icloud` is macOS-only");

#[cfg(all(feature = "macos-nightly-icloud", feature = "macos-sync-test-app"))]
compile_error!("Cargo features `macos-nightly-icloud` and `macos-sync-test-app` are mutually exclusive");

#[cfg(all(feature = "macos-nightly-icloud", feature = "sync-local-test-backend"))]
compile_error!("Cargo features `macos-nightly-icloud` and `sync-local-test-backend` are mutually exclusive");

pub const PROD_IDENTIFIER: &str = "com.wycstudios.quill";
pub const DEV_IDENTIFIER: &str = "com.wycstudios.quill-dev";
pub const SYNC_TEST_IDENTIFIER: &str = "com.wycstudios.quill.test";
pub const SYNC_TEST_DEV_IDENTIFIER: &str = "com.wycstudios.quill.test-dev";

pub const PROD_ICLOUD_CONTAINER_ID: &str = "iCloud.com.wycstudios.quill";
pub const SYNC_TEST_ICLOUD_CONTAINER_ID: &str = "iCloud.com.wycstudios.quill.test";

pub const APPLE_TEAM_ID: &str = "49B2V2W538";
pub const PROD_PRODUCT_NAME: &str = "Quill";
pub const SYNC_TEST_PRODUCT_NAME: &str = "Quill Sync Test";
pub const STANDARD_BUILD_VARIANT: &str = "standard";
pub const NIGHTLY_ICLOUD_BUILD_VARIANT: &str = "macos_nightly_icloud";
pub const SYNC_TEST_BUILD_VARIANT: &str = "macos_sync_test";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildIdentity {
    pub variant: &'static str,
    pub product_name: &'static str,
    pub bundle_id: &'static str,
    pub dev_bundle_id: &'static str,
    pub icloud_container_id: &'static str,
    pub team_id: &'static str,
    pub application_identifier: &'static str,
    pub is_sync_test_app: bool,
    pub is_nightly_icloud: bool,
}

#[cfg(not(any(feature = "macos-sync-test-app", feature = "macos-nightly-icloud")))]
pub const ACTIVE_BUILD_IDENTITY: BuildIdentity = BuildIdentity {
    variant: STANDARD_BUILD_VARIANT,
    product_name: PROD_PRODUCT_NAME,
    bundle_id: PROD_IDENTIFIER,
    dev_bundle_id: DEV_IDENTIFIER,
    icloud_container_id: PROD_ICLOUD_CONTAINER_ID,
    team_id: APPLE_TEAM_ID,
    application_identifier: "49B2V2W538.com.wycstudios.quill",
    is_sync_test_app: false,
    is_nightly_icloud: false,
};

#[cfg(feature = "macos-nightly-icloud")]
pub const ACTIVE_BUILD_IDENTITY: BuildIdentity = BuildIdentity {
    variant: NIGHTLY_ICLOUD_BUILD_VARIANT,
    product_name: PROD_PRODUCT_NAME,
    bundle_id: PROD_IDENTIFIER,
    dev_bundle_id: DEV_IDENTIFIER,
    icloud_container_id: PROD_ICLOUD_CONTAINER_ID,
    team_id: APPLE_TEAM_ID,
    application_identifier: "49B2V2W538.com.wycstudios.quill",
    is_sync_test_app: false,
    is_nightly_icloud: true,
};

#[cfg(feature = "macos-sync-test-app")]
pub const ACTIVE_BUILD_IDENTITY: BuildIdentity = BuildIdentity {
    variant: SYNC_TEST_BUILD_VARIANT,
    product_name: SYNC_TEST_PRODUCT_NAME,
    bundle_id: SYNC_TEST_IDENTIFIER,
    dev_bundle_id: SYNC_TEST_DEV_IDENTIFIER,
    icloud_container_id: SYNC_TEST_ICLOUD_CONTAINER_ID,
    team_id: APPLE_TEAM_ID,
    application_identifier: "49B2V2W538.com.wycstudios.quill.test",
    is_sync_test_app: true,
    is_nightly_icloud: false,
};

#[cfg(not(any(feature = "macos-sync-test-app", feature = "macos-nightly-icloud")))]
#[used]
static QUILL_BUILD_IDENTITY_MARKER: &[u8] =
    b"QUILL_BUILD_IDENTITY_V1:variant=standard;bundle_id=com.wycstudios.quill;container_id=iCloud.com.wycstudios.quill\0";

#[cfg(feature = "macos-nightly-icloud")]
#[used]
static QUILL_BUILD_IDENTITY_MARKER: &[u8] =
    b"QUILL_BUILD_IDENTITY_V1:variant=macos_nightly_icloud;bundle_id=com.wycstudios.quill;container_id=iCloud.com.wycstudios.quill\0";

#[cfg(feature = "macos-sync-test-app")]
#[used]
static QUILL_BUILD_IDENTITY_MARKER: &[u8] =
    b"QUILL_BUILD_IDENTITY_V1:variant=macos_sync_test;bundle_id=com.wycstudios.quill.test;container_id=iCloud.com.wycstudios.quill.test\0";

/// Reference the compile-time build-identity marker so release linkers retain
/// the exact variant signature in `quill-node` and `quill-mcp` binaries.
pub fn build_identity_marker() -> &'static [u8] {
    std::hint::black_box(QUILL_BUILD_IDENTITY_MARKER)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedBuildIdentity {
    pub variant: String,
    pub bundle_id: String,
    pub icloud_container_id: String,
}

impl ExpectedBuildIdentity {
    pub fn active() -> Self {
        Self {
            variant: ACTIVE_BUILD_IDENTITY.variant.to_string(),
            bundle_id: ACTIVE_BUILD_IDENTITY.bundle_id.to_string(),
            icloud_container_id: ACTIVE_BUILD_IDENTITY.icloud_container_id.to_string(),
        }
    }
}

/// Fail closed if the host shell's compile-time build identity disagrees with
/// this native binary's compile-time build identity.
pub fn validate_expected_build_identity(expected: &ExpectedBuildIdentity) -> Result<(), String> {
    if expected.variant != ACTIVE_BUILD_IDENTITY.variant {
        return Err(format!(
            "build variant mismatch: expected {}, native core is {}",
            expected.variant, ACTIVE_BUILD_IDENTITY.variant
        ));
    }
    if expected.bundle_id != ACTIVE_BUILD_IDENTITY.bundle_id {
        return Err(format!(
            "bundle identifier mismatch: expected {}, native core is {}",
            expected.bundle_id, ACTIVE_BUILD_IDENTITY.bundle_id
        ));
    }
    if expected.icloud_container_id != ACTIVE_BUILD_IDENTITY.icloud_container_id {
        return Err(format!(
            "icloud container mismatch: expected {}, native core is {}",
            expected.icloud_container_id, ACTIVE_BUILD_IDENTITY.icloud_container_id
        ));
    }
    if ACTIVE_BUILD_IDENTITY.is_sync_test_app
        && (expected.bundle_id == PROD_IDENTIFIER
            || expected.icloud_container_id == PROD_ICLOUD_CONTAINER_ID)
    {
        return Err("sync test build refused production identity".to_string());
    }
    if !ACTIVE_BUILD_IDENTITY.is_sync_test_app
        && (expected.bundle_id == SYNC_TEST_IDENTIFIER
            || expected.icloud_container_id == SYNC_TEST_ICLOUD_CONTAINER_ID)
    {
        return Err("standard/nightly build refused sync test identity".to_string());
    }
    Ok(())
}

fn path_has_forbidden_component(path: &Path) -> bool {
    for component in path.components() {
        if let Component::Normal(os) = component {
            let s = os.to_string_lossy();
            if s.eq_ignore_ascii_case("Mobile Documents")
                || s == PROD_IDENTIFIER
                || s == DEV_IDENTIFIER
                || s == PROD_ICLOUD_CONTAINER_ID
                || s == "iCloud~com~wycstudios~quill"
            {
                return true;
            }
        }
    }
    false
}

fn existing_ancestors_have_forbidden_canonical_target(path: &Path) -> bool {
    let mut cur = Some(path);
    while let Some(candidate) = cur {
        if let Ok(meta) = std::fs::symlink_metadata(candidate) {
            if meta.file_type().is_symlink() {
                if let Ok(canon) = std::fs::canonicalize(candidate) {
                    if path_has_forbidden_component(&canon) {
                        return true;
                    }
                } else {
                    return true;
                }
            } else if let Ok(canon) = std::fs::canonicalize(candidate) {
                if path_has_forbidden_component(&canon) {
                    return true;
                }
                break;
            }
        }
        cur = candidate.parent();
    }
    false
}

const DIRECT_STORAGE_ENTRIES: &[&str] = &[
    "quill.db",
    "quill.db-wal",
    "quill.db-shm",
    "secrets.db",
    "secrets.db-wal",
    "secrets.db-shm",
    "device.json",
    "books",
    "covers",
    ".sync-install-token",
    ".mcp-notify",
    ".icloud_setting",
    "codex-workspace",
    "dictionaries",
];

const DIRECT_LOG_ENTRIES: &[&str] = &["quill.log"];

fn reject_symlink_if_present(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                Err(format!(
                    "sync test build refused symlinked storage path: {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                ))
            } else {
                Ok(())
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("sync test build failed to inspect storage path".to_string()),
    }
}

/// Reject symlinks at any direct storage entry inside `dir` (DB, WAL/SHM,
/// secrets, device identity, books, covers, etc.) before opening or writing.
pub fn validate_no_symlinked_direct_storage_entries(local_dir: &Path) -> Result<(), String> {
    reject_symlink_if_present(local_dir)?;
    if let Some(parent) = local_dir.parent() {
        reject_symlink_if_present(parent)?;
    }
    for entry in DIRECT_STORAGE_ENTRIES {
        reject_symlink_if_present(&local_dir.join(entry))?;
    }
    Ok(())
}

/// Verify a single data directory is strictly isolated to `com.wycstudios.quill.test`
/// and cannot alias production data, dev data, or iCloud `Mobile Documents`,
/// including via symlinks on the directory or its direct storage entries.
pub fn is_valid_sync_test_data_dir(local_dir: &Path) -> bool {
    let Some(leaf) = local_dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if leaf != SYNC_TEST_IDENTIFIER {
        return false;
    }
    if path_has_forbidden_component(local_dir) {
        return false;
    }
    if validate_no_symlinked_direct_storage_entries(local_dir).is_err() {
        return false;
    }
    !existing_ancestors_have_forbidden_canonical_target(local_dir)
}

/// Validate both the local data root and log directory for `Quill Sync Test.app`
/// before touching any directory or database.
pub fn validate_isolated_sync_test_paths(local_dir: &Path, log_dir: &Path) -> Result<(), String> {
    if !is_valid_sync_test_data_dir(local_dir) {
        return Err(
            "sync test build refused non-isolated local data directory".to_string(),
        );
    }
    let Some(log_leaf) = log_dir.file_name().and_then(|n| n.to_str()) else {
        return Err("sync test build refused log directory without leaf name".to_string());
    };
    if log_leaf != SYNC_TEST_IDENTIFIER || path_has_forbidden_component(log_dir) {
        return Err("sync test build refused non-isolated log directory".to_string());
    }
    reject_symlink_if_present(log_dir)?;
    if let Some(parent) = log_dir.parent() {
        reject_symlink_if_present(parent)?;
    }
    for entry in DIRECT_LOG_ENTRIES {
        reject_symlink_if_present(&log_dir.join(entry))?;
    }
    if existing_ancestors_have_forbidden_canonical_target(log_dir) {
        return Err(
            "sync test build refused log directory resolving into forbidden path".to_string(),
        );
    }
    Ok(())
}

/// Bundle identifier for OS-scoped paths (logs, app_data).
pub fn bundle_identifier(is_dev: bool) -> &'static str {
    if is_dev {
        ACTIVE_BUILD_IDENTITY.dev_bundle_id
    } else {
        ACTIVE_BUILD_IDENTITY.bundle_id
    }
}

/// Resolve the app-data directory under an OS-provided base directory
/// (`~/Library/Application Support` on macOS, `%APPDATA%` on Windows).
pub fn resolve_data_dir_from_base(base_dir: &Path, is_dev: bool) -> PathBuf {
    base_dir.join(bundle_identifier(is_dev))
}

pub fn macos_app_data_dir(home: &Path, is_dev: bool) -> PathBuf {
    home.join("Library")
        .join("Application Support")
        .join(bundle_identifier(is_dev))
}

pub fn windows_app_data_dir(appdata: &Path, is_dev: bool) -> PathBuf {
    appdata.join(bundle_identifier(is_dev))
}

pub fn macos_log_dir(home: &Path, is_dev: bool) -> PathBuf {
    home.join("Library")
        .join("Logs")
        .join(bundle_identifier(is_dev))
}

pub fn windows_log_dir(local_appdata: &Path, is_dev: bool) -> PathBuf {
    local_appdata
        .join(bundle_identifier(is_dev))
        .join("logs")
}

/// Resolve the OS-conventional log directory for this build configuration.
pub fn resolve_log_dir(is_dev: bool) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .expect("HOME env var");
        macos_log_dir(&home, is_dev)
    }
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .expect("LOCALAPPDATA env var");
        windows_log_dir(&base, is_dev)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let identifier = bundle_identifier(is_dev);
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
            })
            .expect("HOME or XDG_DATA_HOME env var");
        base.join(identifier).join("logs")
    }
}

/// Resolve the OS-conventional app-data directory when there is no shell
/// (`quill-mcp` stdio binary and unit tests).
pub fn resolve_app_data_dir(is_dev: bool) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .expect("HOME env var");
        macos_app_data_dir(&home, is_dev)
    }
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .expect("APPDATA env var");
        windows_app_data_dir(&base, is_dev)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let identifier = bundle_identifier(is_dev);
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
            })
            .expect("HOME or XDG_DATA_HOME env var");
        base.join(identifier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn active_build_identity_matches_compile_time_variant() {
        let marker = std::str::from_utf8(build_identity_marker()).unwrap();
        #[cfg(not(any(feature = "macos-sync-test-app", feature = "macos-nightly-icloud")))]
        {
            assert_eq!(ACTIVE_BUILD_IDENTITY.variant, STANDARD_BUILD_VARIANT);
            assert_eq!(ACTIVE_BUILD_IDENTITY.product_name, PROD_PRODUCT_NAME);
            assert_eq!(ACTIVE_BUILD_IDENTITY.bundle_id, PROD_IDENTIFIER);
            assert_eq!(ACTIVE_BUILD_IDENTITY.dev_bundle_id, DEV_IDENTIFIER);
            assert_eq!(
                ACTIVE_BUILD_IDENTITY.icloud_container_id,
                PROD_ICLOUD_CONTAINER_ID
            );
            const {
                assert!(!ACTIVE_BUILD_IDENTITY.is_sync_test_app);
                assert!(!ACTIVE_BUILD_IDENTITY.is_nightly_icloud);
            }
            assert!(marker.contains("variant=standard;"));
            assert!(!marker.contains("macos_sync_test"));
            assert!(!marker.contains("macos_nightly_icloud"));
        }
        #[cfg(feature = "macos-nightly-icloud")]
        {
            assert_eq!(ACTIVE_BUILD_IDENTITY.variant, NIGHTLY_ICLOUD_BUILD_VARIANT);
            assert_eq!(ACTIVE_BUILD_IDENTITY.product_name, PROD_PRODUCT_NAME);
            assert_eq!(ACTIVE_BUILD_IDENTITY.bundle_id, PROD_IDENTIFIER);
            assert_eq!(ACTIVE_BUILD_IDENTITY.dev_bundle_id, DEV_IDENTIFIER);
            assert_eq!(
                ACTIVE_BUILD_IDENTITY.icloud_container_id,
                PROD_ICLOUD_CONTAINER_ID
            );
            const {
                assert!(!ACTIVE_BUILD_IDENTITY.is_sync_test_app);
                assert!(ACTIVE_BUILD_IDENTITY.is_nightly_icloud);
            }
            assert_ne!(ACTIVE_BUILD_IDENTITY.bundle_id, SYNC_TEST_IDENTIFIER);
            assert_ne!(
                ACTIVE_BUILD_IDENTITY.icloud_container_id,
                SYNC_TEST_ICLOUD_CONTAINER_ID
            );
            assert!(marker.contains("variant=macos_nightly_icloud;"));
            assert!(!marker.contains("variant=standard;"));
            assert!(!marker.contains("macos_sync_test"));
        }
        #[cfg(feature = "macos-sync-test-app")]
        {
            assert_eq!(ACTIVE_BUILD_IDENTITY.variant, SYNC_TEST_BUILD_VARIANT);
            assert_eq!(ACTIVE_BUILD_IDENTITY.product_name, SYNC_TEST_PRODUCT_NAME);
            assert_eq!(ACTIVE_BUILD_IDENTITY.bundle_id, SYNC_TEST_IDENTIFIER);
            assert_eq!(
                ACTIVE_BUILD_IDENTITY.dev_bundle_id,
                SYNC_TEST_DEV_IDENTIFIER
            );
            assert_eq!(
                ACTIVE_BUILD_IDENTITY.icloud_container_id,
                SYNC_TEST_ICLOUD_CONTAINER_ID
            );
            const {
                assert!(ACTIVE_BUILD_IDENTITY.is_sync_test_app);
                assert!(!ACTIVE_BUILD_IDENTITY.is_nightly_icloud);
            }
            assert_ne!(ACTIVE_BUILD_IDENTITY.bundle_id, PROD_IDENTIFIER);
            assert_ne!(
                ACTIVE_BUILD_IDENTITY.icloud_container_id,
                PROD_ICLOUD_CONTAINER_ID
            );
            assert!(marker.contains("variant=macos_sync_test;"));
            assert!(!marker.contains("variant=standard;"));
            assert!(!marker.contains("macos_nightly_icloud"));
        }
    }

    #[test]
    fn expected_build_identity_rejects_cross_variant_mismatches() {
        assert!(validate_expected_build_identity(&ExpectedBuildIdentity::active()).is_ok());

        for other_variant in [
            STANDARD_BUILD_VARIANT,
            NIGHTLY_ICLOUD_BUILD_VARIANT,
            SYNC_TEST_BUILD_VARIANT,
        ] {
            if other_variant == ACTIVE_BUILD_IDENTITY.variant {
                continue;
            }
            let wrong_variant = ExpectedBuildIdentity {
                variant: other_variant.to_string(),
                ..ExpectedBuildIdentity::active()
            };
            assert!(validate_expected_build_identity(&wrong_variant).is_err());
        }

        let wrong_bundle = ExpectedBuildIdentity {
            bundle_id: if ACTIVE_BUILD_IDENTITY.is_sync_test_app {
                PROD_IDENTIFIER.to_string()
            } else {
                SYNC_TEST_IDENTIFIER.to_string()
            },
            ..ExpectedBuildIdentity::active()
        };
        assert!(validate_expected_build_identity(&wrong_bundle).is_err());

        let wrong_container = ExpectedBuildIdentity {
            icloud_container_id: if ACTIVE_BUILD_IDENTITY.is_sync_test_app {
                PROD_ICLOUD_CONTAINER_ID.to_string()
            } else {
                SYNC_TEST_ICLOUD_CONTAINER_ID.to_string()
            },
            ..ExpectedBuildIdentity::active()
        };
        assert!(validate_expected_build_identity(&wrong_container).is_err());
    }

    #[test]
    fn sync_test_path_validator_accepts_only_isolated_test_roots() {
        let dir = TempDir::new().unwrap();
        let good_local = dir
            .path()
            .join("Library/Application Support")
            .join(SYNC_TEST_IDENTIFIER);
        let good_logs = dir.path().join("Library/Logs").join(SYNC_TEST_IDENTIFIER);
        assert!(validate_isolated_sync_test_paths(&good_local, &good_logs).is_ok());

        let prod_local = dir
            .path()
            .join("Library/Application Support")
            .join(PROD_IDENTIFIER);
        assert!(validate_isolated_sync_test_paths(&prod_local, &good_logs).is_err());

        let dev_local = dir
            .path()
            .join("Library/Application Support")
            .join(DEV_IDENTIFIER);
        assert!(validate_isolated_sync_test_paths(&dev_local, &good_logs).is_err());

        let icloud_local = dir
            .path()
            .join("Library/Mobile Documents")
            .join(SYNC_TEST_IDENTIFIER);
        assert!(validate_isolated_sync_test_paths(&icloud_local, &good_logs).is_err());

        let prod_logs = dir.path().join("Library/Logs").join(PROD_IDENTIFIER);
        assert!(validate_isolated_sync_test_paths(&good_local, &prod_logs).is_err());

        #[cfg(unix)]
        {
            let prod_target = dir.path().join("real").join(PROD_IDENTIFIER);
            std::fs::create_dir_all(&prod_target).unwrap();
            let sym_local = dir.path().join("sym").join(SYNC_TEST_IDENTIFIER);
            std::fs::create_dir_all(sym_local.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&prod_target, &sym_local).unwrap();
            assert!(validate_isolated_sync_test_paths(&sym_local, &good_logs).is_err());

            // Symlinked direct storage entries inside an otherwise isolated root must fail closed.
            let sentinel_dir = dir.path().join("sentinel-target");
            std::fs::create_dir_all(&sentinel_dir).unwrap();
            let sentinel_file = sentinel_dir.join("sentinel.bin");
            std::fs::write(&sentinel_file, b"sentinel").unwrap();

            for entry in ["quill.db", "secrets.db", "device.json", "books", "covers"] {
                let case_root = dir.path().join(format!("case-{entry}"));
                let case_local = case_root
                    .join("Library/Application Support")
                    .join(SYNC_TEST_IDENTIFIER);
                let case_logs = case_root.join("Library/Logs").join(SYNC_TEST_IDENTIFIER);
                std::fs::create_dir_all(&case_local).unwrap();
                std::fs::create_dir_all(&case_logs).unwrap();
                let target = if matches!(entry, "books" | "covers") {
                    sentinel_dir.as_path()
                } else {
                    sentinel_file.as_path()
                };
                std::os::unix::fs::symlink(target, case_local.join(entry)).unwrap();
                assert!(
                    validate_isolated_sync_test_paths(&case_local, &case_logs).is_err(),
                    "symlinked {entry} must be rejected"
                );
            }

            // Symlinked quill.log inside log_dir must also fail closed.
            let log_case_root = dir.path().join("case-log-file");
            let log_case_local = log_case_root
                .join("Library/Application Support")
                .join(SYNC_TEST_IDENTIFIER);
            let log_case_logs = log_case_root.join("Library/Logs").join(SYNC_TEST_IDENTIFIER);
            std::fs::create_dir_all(&log_case_local).unwrap();
            std::fs::create_dir_all(&log_case_logs).unwrap();
            std::os::unix::fs::symlink(&sentinel_file, log_case_logs.join("quill.log")).unwrap();
            assert!(validate_isolated_sync_test_paths(&log_case_local, &log_case_logs).is_err());

            // Symlinked Application Support parent directory must fail closed.
            let parent_case_root = dir.path().join("case-parent-sym");
            std::fs::create_dir_all(parent_case_root.join("Library")).unwrap();
            std::os::unix::fs::symlink(
                &sentinel_dir,
                parent_case_root.join("Library/Application Support"),
            )
            .unwrap();
            let parent_case_local = parent_case_root
                .join("Library/Application Support")
                .join(SYNC_TEST_IDENTIFIER);
            let parent_case_logs = parent_case_root
                .join("Library/Logs")
                .join(SYNC_TEST_IDENTIFIER);
            assert!(
                validate_isolated_sync_test_paths(&parent_case_local, &parent_case_logs).is_err()
            );
        }
    }

    #[test]
    fn pins_macos_prod_and_dev_app_data_dirs() {
        let home = Path::new("/Users/tester");
        assert_eq!(
            macos_app_data_dir(home, false),
            PathBuf::from("/Users/tester/Library/Application Support")
                .join(ACTIVE_BUILD_IDENTITY.bundle_id)
        );
        assert_eq!(
            macos_app_data_dir(home, true),
            PathBuf::from("/Users/tester/Library/Application Support")
                .join(ACTIVE_BUILD_IDENTITY.dev_bundle_id)
        );
    }

    #[test]
    fn pins_windows_prod_and_dev_app_data_dirs() {
        let appdata = Path::new(r"C:\Users\tester\AppData\Roaming");
        assert_eq!(
            windows_app_data_dir(appdata, false),
            Path::new(r"C:\Users\tester\AppData\Roaming").join(ACTIVE_BUILD_IDENTITY.bundle_id)
        );
        assert_eq!(
            windows_app_data_dir(appdata, true),
            Path::new(r"C:\Users\tester\AppData\Roaming").join(ACTIVE_BUILD_IDENTITY.dev_bundle_id)
        );
    }

    #[test]
    fn resolve_data_dir_from_base_applies_dev_suffix() {
        let base = Path::new("/tmp/appdata");
        assert_eq!(
            resolve_data_dir_from_base(base, false),
            PathBuf::from("/tmp/appdata").join(ACTIVE_BUILD_IDENTITY.bundle_id)
        );
        assert_eq!(
            resolve_data_dir_from_base(base, true),
            PathBuf::from("/tmp/appdata").join(ACTIVE_BUILD_IDENTITY.dev_bundle_id)
        );
    }

    #[test]
    fn resolve_log_dir_uses_dev_suffix_when_dev() {
        let dir = resolve_log_dir(true);
        let dir_str = dir.to_string_lossy().to_string();
        let expected_dev = ACTIVE_BUILD_IDENTITY.dev_bundle_id;
        assert!(
            dir_str.contains(expected_dev),
            "dev log dir {dir_str} should contain {expected_dev}",
        );
        let stripped = dir_str.replace(expected_dev, "");
        assert!(
            !stripped.contains(PROD_IDENTIFIER),
            "dev log dir {dir_str} leaks the prod identifier outside the -dev suffix",
        );
    }

    #[test]
    fn pins_macos_and_windows_log_dirs() {
        let home = Path::new("/Users/tester");
        assert_eq!(
            macos_log_dir(home, false),
            PathBuf::from("/Users/tester/Library/Logs").join(ACTIVE_BUILD_IDENTITY.bundle_id)
        );
        assert_eq!(
            macos_log_dir(home, true),
            PathBuf::from("/Users/tester/Library/Logs").join(ACTIVE_BUILD_IDENTITY.dev_bundle_id)
        );

        let local = Path::new(r"C:\Users\tester\AppData\Local");
        assert_eq!(
            windows_log_dir(local, false),
            local.join(ACTIVE_BUILD_IDENTITY.bundle_id).join("logs")
        );
        assert_eq!(
            windows_log_dir(local, true),
            local.join(ACTIVE_BUILD_IDENTITY.dev_bundle_id).join("logs")
        );
    }
}
